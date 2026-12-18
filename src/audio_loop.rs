use crate::backend::Layout;
use crate::device::{AudioDevice, StreamConfig};
use cpal::traits::{DeviceTrait, StreamTrait};
use rtrb::RingBuffer;
use std::{
    collections::{HashMap, VecDeque},
    ops::Range,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use thiserror::Error;

pub use cpal::{Error as StreamError, ErrorKind as StreamErrorKind};

/// A handle to an audio loop that can be started and stopped.
///
/// This handle is `Send + Sync + Clone` and can be stored in application state.
/// The actual audio stream is created when `start()` is called and destroyed
/// when `stop()` is called. Subscriptions persist across start/stop cycles.
pub struct AudioLoopHandle<R>
where
    R: Runner,
{
    inner: Arc<AudioLoopHandleInner<R>>,
}

struct AudioLoopHandleInner<R>
where
    R: Runner,
{
    /// State shared with the update thread
    shared: Arc<Shared<R>>,

    /// Flag to signal the update thread to exit (on Drop)
    thread_alive: Arc<AtomicBool>,

    /// Update thread handle for joining on drop
    update_thread_handle: Mutex<Option<thread::JoinHandle<()>>>,

    /// Thread handle for unparking the update thread
    update_thread: Mutex<Option<thread::Thread>>,

    /// Sizes of the command and error queues created for each stream
    capacities: QueueCapacities,
}

/// How many items the audio loop's command and error queues can hold.
///
/// Every stream gets fresh queues of these sizes when it starts. What happens when one fills up
/// differs per queue, as documented on each field. The runner sizes the update and garbage queues
/// instead; see [`Runner::update_capacity`] and [`Runner::garbage_capacity`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueCapacities {
    /// Commands sent to the runner that haven't been handled yet; further sends fail with
    /// [`CommandError::QueueFull`]
    pub commands: usize,

    /// Stream errors that haven't reached the error subscribers yet; further errors are counted in
    /// [`ErrorBatch::dropped`]
    pub errors: usize,
}

/// How much of its time budget the audio callback used over a span of callbacks.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Load {
    /// Time spent inside the callback, summed over the span
    pub busy: Duration,

    /// Audio time those callbacks delivered, summed: each callback's frames ÷ the stream's rate
    pub budget: Duration,

    /// The highest busy ÷ budget of a single callback in the span; 0 when the span is empty
    pub peak: f32,
}

impl Load {
    /// The share of the budget used across the span, or `None` when no callback ran.
    ///
    /// Above 1.0 means the callbacks took longer than the audio they delivered.
    pub fn average(&self) -> Option<f32> {
        if self.budget.is_zero() {
            return None;
        }
        Some((self.busy.as_secs_f64() / self.budget.as_secs_f64()) as f32)
    }
}

/// The audio callback's load since the last take, shared lock-free with the audio thread.
///
/// The writer adds busy before frames and [`take`](Self::take) swaps them in that same order, so a
/// callback recorded during a take is split across two takes at most, and nothing is lost.
#[derive(Debug, Default)]
struct LoadMeter {
    /// Nanoseconds spent inside the callback
    busy_nanos: AtomicU64,

    /// Frames the callbacks delivered
    frames: AtomicU64,

    /// Bits of the highest single-callback busy ÷ budget, an `f32` that is non-negative and finite
    peak: AtomicU32,
}

impl LoadMeter {
    /// Add one callback's busy time and frames at the stream's rate; frames must be non-zero.
    fn record(&self, busy: Duration, frames: u64, rate: u32) {
        let ratio = (busy.as_secs_f64() * f64::from(rate) / frames as f64) as f32;
        debug_assert!(
            ratio.is_finite() && ratio >= 0.0,
            "load ratio {ratio} is not a non-negative finite number"
        );

        self.busy_nanos
            .fetch_add(busy.as_nanos() as u64, Ordering::Relaxed);
        self.frames.fetch_add(frames, Ordering::Relaxed);
        // For non-negative finite floats, ordering their bits as u32 matches ordering the floats
        self.peak.fetch_max(ratio.to_bits(), Ordering::Relaxed);
    }

    /// Return the load since the last take, timing its frames at `rate`, and start a new span.
    ///
    /// The rate must be non-zero.
    fn take(&self, rate: u32) -> Load {
        let busy = self.busy_nanos.swap(0, Ordering::Relaxed);
        let frames = self.frames.swap(0, Ordering::Relaxed);
        let peak = self.peak.swap(0, Ordering::Relaxed);
        // Whole seconds first, so dividing the remainder stays accurate to the nanosecond
        let whole = frames / u64::from(rate);
        let rest = frames % u64::from(rate);
        Load {
            busy: Duration::from_nanos(busy),
            budget: Duration::from_secs(whole) + Duration::from_secs(rest) / rate,
            peak: f32::from_bits(peak),
        }
    }
}

/// State shared between the handle and the update thread
struct Shared<R>
where
    R: Runner,
{
    /// The generation for the next stream; held for the whole of `start` and `stop` (and the
    /// update thread's fatal-error stop), so each runs as a single transition
    lifecycle: Mutex<u64>,

    /// The running stream, its config and its command queue (if running)
    stream: Mutex<Option<RunningStream<R::Command>>>,

    /// Update receivers of current and stopped streams, oldest first; each is dropped once its
    /// stream is gone and it has been drained
    update_receivers: Mutex<VecDeque<UpdateReceiver<R::Update>>>,

    /// Error receivers of current and stopped streams, kept the same way
    error_receivers: Mutex<VecDeque<ErrorReceiver>>,

    /// Garbage receivers of current and stopped streams, kept the same way
    garbage_receivers: Mutex<VecDeque<GarbageReceiver<R::Garbage>>>,

    /// The subscribers for updates - persists across start/stop cycles
    subscribers: Mutex<SubscriptionMap<UpdateSubscriberFn<R::Update>>>,

    /// The subscribers for stream errors - persists across start/stop cycles
    error_subscribers: Mutex<SubscriptionMap<ErrorSubscriberFn>>,
}

/// A running stream, owned by the handle
struct RunningStream<C> {
    /// Dropping this stops the audio callback
    stream: cpal::Stream,

    /// Tells this stream apart from earlier and later ones
    generation: u64,

    /// The config the stream was built with
    config: StreamConfig,

    /// Producer of the command queue drained by the audio callback
    commands: rtrb::Producer<C>,

    /// The audio callback's load, written by the callback and taken by [`AudioLoopHandle::load`]
    load: Arc<LoadMeter>,
}

/// Identifies one run of the loop, from a call to [`AudioLoopHandle::start`] to the stream's stop.
///
/// The caller picks it and the loop only copies it into every batch the run delivers; making it
/// unique is up to the caller. It is picked rather than returned because a run's first batches
/// can be delivered before `start` returns. A stopped run's leftover batches may still arrive after
/// its stop batch and after a later `start`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RunId(pub u64);

/// The update thread's side of a stream's update queue
struct UpdateReceiver<U> {
    /// Consumer of the updates sent by the runner
    updates: rtrb::Consumer<U>,

    /// The run the stream belongs to
    run: RunId,
}

/// The update thread's side of a stream's error queue
struct ErrorReceiver {
    /// Consumer of the errors reported by the stream
    errors: rtrb::Consumer<StreamError>,

    /// Errors dropped because the queue was full, since the last batch
    dropped: Arc<AtomicUsize>,

    /// The run the stream belongs to
    run: RunId,

    /// The generation of the stream reporting into this queue
    generation: u64,
}

/// The update thread's side of a stream's garbage queue
struct GarbageReceiver<G> {
    /// Consumer of the values retired by the runner
    garbage: rtrb::Consumer<G>,
}

/// Updates sent by one run's runner since the last batch.
#[derive(Debug)]
pub struct UpdateBatch<'a, U> {
    /// The run that sent the updates; may be a stopped one whose leftovers arrive late
    pub run: RunId,

    /// The updates, in the order they were sent
    pub updates: &'a [U],
}

/// Errors reported by one run's stream since the last batch.
#[derive(Debug)]
pub struct ErrorBatch<'a> {
    /// The run that reported the errors; may be a stopped one whose leftovers arrive late
    pub run: RunId,

    /// The errors, in the order they were reported
    pub errors: &'a [StreamError],

    /// Errors lost because the error queue was full, reported before the ones in `errors`
    pub dropped: usize,

    /// Whether the run was stopped because of an error in this batch.
    ///
    /// The loop stops itself on [`StreamErrorKind::DeviceNotAvailable`] and
    /// [`StreamErrorKind::StreamInvalidated`], after which the stream can't continue. By the
    /// time this batch is delivered, the run named in it no longer runs, though the loop may have
    /// been started again since.
    pub stopped: bool,
}

type UpdateSubscriberFn<T> = dyn FnMut(&UpdateBatch<'_, T>) + Send;
type ErrorSubscriberFn = dyn FnMut(&ErrorBatch<'_>) + Send;

struct SubscriptionMap<F: ?Sized> {
    map: HashMap<u64, Box<F>>,
    next_key: u64,
}

impl<F: ?Sized> SubscriptionMap<F> {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            next_key: 0,
        }
    }

    fn insert(&mut self, callback: Box<F>) -> u64 {
        let key = self.next_key;
        self.next_key += 1;
        self.map.insert(key, callback);
        key
    }

    fn remove(&mut self, key: u64) -> bool {
        self.map.remove(&key).is_some()
    }
}

impl<R> Shared<R>
where
    R: Runner,
{
    /// Take the running stream out, if any and if it has the given generation.
    ///
    /// The caller must hold `lifecycle`, and drops the stream after this returns, outside the
    /// `stream` lock.
    fn take_stream(&self, generation: Option<u64>) -> Option<RunningStream<R::Command>> {
        let mut stream = self.stream.lock().unwrap();
        match &*stream {
            Some(running) if generation.is_none_or(|g| g == running.generation) => stream.take(),
            _ => None,
        }
    }

    /// Drain every queue, stop a fatally failed stream, dispatch the batches and drop garbage.
    ///
    /// Each update or error receiver that yielded something becomes one batch, oldest receiver
    /// first. Retired values are dropped after dispatch, so a large drop doesn't delay the batches
    /// drained in the same pump. Receivers whose stream is gone are dropped once drained.
    ///
    /// Returns whether the stream was stopped, in which case its queues should be drained once
    /// more.
    fn pump(&self, buffers: &mut PumpBuffers<R::Update>) -> bool {
        let PumpBuffers {
            updates,
            update_spans,
            errors,
            error_spans,
        } = buffers;

        self.update_receivers
            .lock()
            .unwrap()
            .retain_mut(|receiver| {
                let start = updates.len();
                let abandoned = consume_queue(&mut receiver.updates, |chunk| updates.extend(chunk));
                if updates.len() > start {
                    update_spans.push(UpdateSpan {
                        run: receiver.run,
                        range: start..updates.len(),
                    });
                }
                !abandoned
            });

        let mut fatal_generation = None;
        self.error_receivers.lock().unwrap().retain_mut(|receiver| {
            let start = errors.len();
            let abandoned = consume_queue(&mut receiver.errors, |chunk| errors.extend(chunk));
            let dropped = receiver.dropped.swap(0, Ordering::Relaxed);
            if errors[start..].iter().any(|e| stops_stream(e.kind())) {
                fatal_generation = Some(receiver.generation);
            }
            if errors.len() > start || dropped > 0 {
                error_spans.push(ErrorSpan {
                    generation: receiver.generation,
                    run: receiver.run,
                    range: start..errors.len(),
                    dropped,
                });
            }
            !abandoned
        });

        // Stop off the audio thread; dropping a stream from inside its own callbacks can deadlock
        let stopped_generation = fatal_generation.filter(|&generation| {
            let _lifecycle = self.lifecycle.lock().unwrap();
            let stream = self.take_stream(Some(generation));
            stream.is_some()
        });

        // Dispatch each run's updates to each subscriber in a single call, so consumers can
        // amortize per-update work
        if !update_spans.is_empty() {
            let mut subscribers = self.subscribers.lock().unwrap();
            for span in update_spans.drain(..) {
                let batch = UpdateBatch {
                    run: span.run,
                    updates: &updates[span.range],
                };
                for subscriber in subscribers.map.values_mut() {
                    subscriber(&batch);
                }
            }
            updates.clear();
        }

        if !error_spans.is_empty() {
            let mut subscribers = self.error_subscribers.lock().unwrap();
            for span in error_spans.drain(..) {
                let batch = ErrorBatch {
                    run: span.run,
                    errors: &errors[span.range],
                    dropped: span.dropped,
                    stopped: stopped_generation == Some(span.generation),
                };
                for subscriber in subscribers.map.values_mut() {
                    subscriber(&batch);
                }
            }
            errors.clear();
        }

        self.garbage_receivers
            .lock()
            .unwrap()
            .retain_mut(|receiver| {
                !consume_queue(&mut receiver.garbage, |chunk| chunk.commit_all())
            });

        stopped_generation.is_some()
    }
}

/// The update thread's buffers, reused across pumps, so draining allocates only to grow them.
struct PumpBuffers<U> {
    /// Updates drained from every receiver, one receiver after another
    updates: Vec<U>,

    /// Which part of `updates` each receiver yielded, oldest receiver first
    update_spans: Vec<UpdateSpan>,

    /// Errors drained from every receiver, one receiver after another
    errors: Vec<StreamError>,

    /// Which part of `errors` each receiver yielded, oldest receiver first
    error_spans: Vec<ErrorSpan>,
}

impl<U> PumpBuffers<U> {
    fn new(capacities: &QueueCapacities) -> Self {
        Self {
            updates: Vec::new(),
            update_spans: Vec::new(),
            errors: Vec::with_capacity(capacities.errors),
            error_spans: Vec::new(),
        }
    }
}

/// The updates one receiver yielded in a pump
struct UpdateSpan {
    run: RunId,
    range: Range<usize>,
}

/// The errors one receiver yielded in a pump
struct ErrorSpan {
    generation: u64,
    run: RunId,
    range: Range<usize>,
    dropped: usize,
}

/// Hand everything in `queue` to `consume`, returning whether its producer is gone.
fn consume_queue<T>(
    queue: &mut rtrb::Consumer<T>,
    mut consume: impl FnMut(rtrb::chunks::ReadChunk<'_, T>),
) -> bool {
    let mut read = |queue: &mut rtrb::Consumer<T>| {
        if let Ok(chunk) = queue.read_chunk(queue.slots()) {
            consume(chunk);
        }
    };
    read(queue);
    let abandoned = queue.is_abandoned();
    if abandoned {
        // Catch anything pushed between the read and the producer going away
        read(queue);
    }
    abandoned
}

/// Whether an error means the stream can't continue, so the loop stops itself.
fn stops_stream(kind: StreamErrorKind) -> bool {
    matches!(
        kind,
        StreamErrorKind::DeviceNotAvailable | StreamErrorKind::StreamInvalidated
    )
}

impl<R> AudioLoopHandle<R>
where
    R: Runner + 'static,
{
    /// Create a new inactive audio loop handle.
    ///
    /// The handle starts in a stopped state. Call `start()` to begin audio processing.
    ///
    /// # Parameters
    /// - `capacities`: Sizes of each stream's command and error queues; the runner sizes its update
    ///   and garbage queues through [`Runner::update_capacity`] and [`Runner::garbage_capacity`]
    pub fn new(capacities: QueueCapacities) -> Self {
        let shared = Arc::new(Shared {
            lifecycle: Mutex::new(0),
            stream: Mutex::new(None),
            update_receivers: Mutex::new(VecDeque::new()),
            error_receivers: Mutex::new(VecDeque::new()),
            garbage_receivers: Mutex::new(VecDeque::new()),
            subscribers: Mutex::new(SubscriptionMap::new()),
            error_subscribers: Mutex::new(SubscriptionMap::new()),
        });
        let thread_alive = Arc::new(AtomicBool::new(true));

        // Spawn the persistent update thread
        let (update_thread_handle, update_thread) = {
            let shared = Arc::clone(&shared);
            let thread_alive = Arc::clone(&thread_alive);

            // Channel to pass the thread handle to itself
            let (tx, rx) = std::sync::mpsc::sync_channel::<thread::Thread>(1);

            let handle = thread::spawn({
                let mut buffers = PumpBuffers::new(&capacities);
                move || {
                    // Get our own thread handle
                    let _self_handle = rx.recv().unwrap();

                    loop {
                        // Check if we should exit
                        if !thread_alive.load(Ordering::SeqCst) {
                            break;
                        }

                        // A fatal-error stop leaves the stopped stream's queues to drain
                        if shared.pump(&mut buffers) {
                            continue;
                        }

                        // Park until woken by audio callback, start/stop, or shutdown
                        if thread_alive.load(Ordering::SeqCst) {
                            thread::park();
                        }
                    }
                }
            });

            let thread_handle = handle.thread().clone();
            tx.send(thread_handle.clone()).unwrap();
            (handle, thread_handle)
        };

        Self {
            inner: Arc::new(AudioLoopHandleInner {
                shared,
                thread_alive,
                update_thread_handle: Mutex::new(Some(update_thread_handle)),
                update_thread: Mutex::new(Some(update_thread)),
                capacities,
            }),
        }
    }

    /// Start the audio loop with the given device, configuration, and runner.
    ///
    /// # Parameters
    /// - `device`: The audio device to use
    /// - `config`: The stream configuration
    /// - `runner`: The runner that will process audio and handle commands
    /// - `run`: The id every batch of this run is delivered with; see [`RunId`]
    ///
    /// # Errors
    /// Returns an error if the config's sample rate is 0 ([`AudioLoopStartError::ZeroSampleRate`]),
    /// if already running or if stream creation fails. On backends that check the config against
    /// the device, CoreAudio among them, one it doesn't support (such as a [`BufferSize::Fixed`]
    /// size outside its range) fails with [`AudioLoopStartError::BuildStream`] of kind
    /// [`StreamErrorKind::UnsupportedConfig`].
    ///
    /// [`BufferSize::Fixed`]: crate::device::BufferSize::Fixed
    pub fn start(
        &self,
        device: AudioDevice,
        config: StreamConfig,
        mut runner: R,
        run: RunId,
    ) -> Result<(), AudioLoopStartError> {
        if config.sample_rate == 0 {
            return Err(AudioLoopStartError::ZeroSampleRate);
        }

        // Create the queues before taking the lifecycle lock, so a panic over a capacity (from the
        // runner or rtrb) can't poison it
        let (command_sender, mut command_receiver) =
            RingBuffer::new(self.inner.capacities.commands);
        let (mut update_sender, update_receiver) = RingBuffer::new(runner.update_capacity());
        let (mut error_sender, error_receiver) = RingBuffer::new(self.inner.capacities.errors);
        let dropped_errors = Arc::new(AtomicUsize::new(0));
        let (mut garbage_sender, garbage_receiver) = RingBuffer::new(runner.garbage_capacity());
        let load = Arc::new(LoadMeter::default());

        let shared = &self.inner.shared;
        let mut next_generation = shared.lifecycle.lock().unwrap();

        // Check if already running
        if shared.stream.lock().unwrap().is_some() {
            return Err(AudioLoopStartError::AlreadyRunning);
        }

        let generation = *next_generation;
        *next_generation += 1;

        // Prepare data for the audio and error callbacks
        let update_thread = self.inner.update_thread.lock().unwrap().clone();
        let error_update_thread = update_thread.clone();
        let error_dropped = Arc::clone(&dropped_errors);
        let channels = config.channels as usize;
        let sample_rate = config.sample_rate;
        let callback_load = Arc::clone(&load);
        let cpal_config: cpal::StreamConfig = (&config).into();
        let mut clock = FrameClock::new();

        let stream = device
            .inner()
            .build_output_stream(
                cpal_config,
                move |data: &mut [f32], info: &cpal::OutputCallbackInfo| {
                    let began = Instant::now();

                    // Handle commands queued since the last callback
                    while let Ok(command) = command_receiver.pop() {
                        runner.handle_command(
                            command,
                            |update| push_or_hand_back(&mut update_sender, update),
                            |value| push_or_hand_back(&mut garbage_sender, value),
                        );
                    }

                    debug_assert_eq!(data.len() % channels, 0, "partial frame in buffer");
                    let frames = data.len() / channels;
                    let timing = clock.advance(frames, info.timestamp());

                    runner.run(
                        data,
                        Layout::Interleaved,
                        frames,
                        timing,
                        |update| push_or_hand_back(&mut update_sender, update),
                        |value| push_or_hand_back(&mut garbage_sender, value),
                    );

                    // Wake the update thread to deliver new updates and drop retired values
                    if let Some(ref thread) = update_thread {
                        thread.unpark();
                    }

                    // A callback without frames has no budget to measure against
                    if frames > 0 {
                        callback_load.record(began.elapsed(), frames as u64, sample_rate);
                    }
                },
                move |err| {
                    // May run on the audio thread, so this stays as lock-free as the data callback
                    report_error(&mut error_sender, &error_dropped, err);

                    if let Some(ref thread) = error_update_thread {
                        thread.unpark();
                    }
                },
                None,
            )
            .map_err(AudioLoopStartError::BuildStream)?;

        // Start playing
        stream.play().map_err(AudioLoopStartError::PlayStream)?;

        // Pass the update, error and garbage receivers to the update thread
        shared
            .update_receivers
            .lock()
            .unwrap()
            .push_back(UpdateReceiver {
                updates: update_receiver,
                run,
            });

        shared
            .error_receivers
            .lock()
            .unwrap()
            .push_back(ErrorReceiver {
                errors: error_receiver,
                dropped: dropped_errors,
                run,
                generation,
            });

        shared
            .garbage_receivers
            .lock()
            .unwrap()
            .push_back(GarbageReceiver {
                garbage: garbage_receiver,
            });

        // Store the stream, which marks the loop as running
        *shared.stream.lock().unwrap() = Some(RunningStream {
            stream,
            generation,
            config,
            commands: command_sender,
            load,
        });

        Ok(())
    }

    /// Stop the audio loop.
    ///
    /// Subscribers are preserved and will continue receiving updates
    /// when the loop is started again.
    ///
    /// # Returns
    /// `true` if the loop was running and is now stopped, `false` if already stopped.
    pub fn stop(&self) -> bool {
        let _lifecycle = self.inner.shared.lifecycle.lock().unwrap();

        // Drop the stream outside the lock, which stops the audio callback
        let Some(stream) = self.inner.shared.take_stream(None) else {
            return false;
        };
        drop(stream);

        // Wake the update thread so it can deliver what the stream left in its queues
        if let Some(ref thread) = *self.inner.update_thread.lock().unwrap() {
            thread.unpark();
        }

        true
    }

    /// Check if the audio loop is currently running.
    pub fn is_running(&self) -> bool {
        self.inner.shared.stream.lock().unwrap().is_some()
    }

    /// Get the sample rate if the loop is running.
    pub fn sample_rate(&self) -> Option<u32> {
        self.inner
            .shared
            .stream
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| s.config.sample_rate)
    }

    /// Get the channel count if the loop is running.
    pub fn channel_count(&self) -> Option<usize> {
        self.inner
            .shared
            .stream
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| s.config.channels as usize)
    }

    /// Get the number of frames per callback the running stream reports.
    ///
    /// Read from the live stream rather than the requested config, so it also gives a size for
    /// [`BufferSize::Default`]. It is the backend's estimate: whether it tracks changes during the
    /// stream differs per backend, and a callback can still deliver a different number of frames.
    ///
    /// # Errors
    /// Returns an error if the loop is not running, or if the backend can't report the size; the
    /// latter is [`StreamErrorKind::UnsupportedOperation`] on backends with no way to query it.
    ///
    /// [`BufferSize::Default`]: crate::device::BufferSize::Default
    pub fn buffer_size(&self) -> Result<u32, BufferSizeError> {
        match &*self.inner.shared.stream.lock().unwrap() {
            Some(running) => running.stream.buffer_size().map_err(BufferSizeError::Query),
            None => Err(BufferSizeError::NotRunning),
        }
    }

    /// The callback's load since the last call, or `None` if the loop isn't running.
    ///
    /// Reading resets the span, for every clone of the handle: two readers split the callbacks
    /// between them. The time cpal and the OS spend before and after the callback isn't counted.
    /// A callback that finishes during a read can be split across that read and the next.
    pub fn load(&self) -> Option<Load> {
        self.inner
            .shared
            .stream
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| s.load.take(s.config.sample_rate))
    }

    /// Send a command to the runner in the audio loop.
    ///
    /// Never blocks: the command is queued for the next audio callback, and handed back in the
    /// error if it can't be.
    ///
    /// # Errors
    /// Returns an error if the loop is not running, if the command queue is full, or if the
    /// stream is gone.
    pub fn send_command(&self, command: R::Command) -> Result<(), CommandError<R::Command>> {
        match &mut *self.inner.shared.stream.lock().unwrap() {
            Some(stream) => push_command(&mut stream.commands, command),
            None => Err(CommandError::NotRunning(command)),
        }
    }

    /// Register a listener for updates coming from the audio loop.
    ///
    /// The callback receives a batch for each stream whose queue yielded updates when the update
    /// thread drained it, oldest stream first and each in arrival order. A run can get more than one
    /// batch between two wake-ups. Subscriptions persist across start/stop cycles.
    ///
    /// # Warning
    /// The callback must not call `subscribe` or `unsubscribe` - doing so will deadlock.
    pub fn subscribe<F>(&self, callback: F) -> Subscription
    where
        F: FnMut(&UpdateBatch<'_, R::Update>) + Send + 'static,
    {
        let id = self
            .inner
            .shared
            .subscribers
            .lock()
            .unwrap()
            .insert(Box::new(callback));
        Subscription(id)
    }

    /// Unregister a listener for updates coming from the audio loop.
    ///
    /// # Warning
    /// Must not be called from within a subscriber callback - doing so will deadlock.
    pub fn unsubscribe(&self, subscription: Subscription) -> bool {
        self.inner
            .shared
            .subscribers
            .lock()
            .unwrap()
            .remove(subscription.0)
    }

    /// Register a listener for errors reported by the audio stream.
    ///
    /// The callback runs on the update thread and receives a batch for each stream whose queue
    /// yielded errors when the update thread drained it, oldest stream first and each in the order
    /// the errors were reported. A run can get more than one batch between two wake-ups.
    /// Subscriptions persist across start/stop cycles.
    ///
    /// # Warning
    /// The callback must not call `subscribe_errors` or `unsubscribe_errors` - doing so will
    /// deadlock.
    pub fn subscribe_errors<F>(&self, callback: F) -> ErrorSubscription
    where
        F: FnMut(&ErrorBatch<'_>) + Send + 'static,
    {
        let id = self
            .inner
            .shared
            .error_subscribers
            .lock()
            .unwrap()
            .insert(Box::new(callback));
        ErrorSubscription(id)
    }

    /// Unregister a listener for errors reported by the audio stream.
    ///
    /// # Warning
    /// Must not be called from within an error subscriber callback - doing so will deadlock.
    pub fn unsubscribe_errors(&self, subscription: ErrorSubscription) -> bool {
        self.inner
            .shared
            .error_subscribers
            .lock()
            .unwrap()
            .remove(subscription.0)
    }
}

/// Queue a value for the update thread, handing it back if the queue is full.
fn push_or_hand_back<T>(queue: &mut rtrb::Producer<T>, value: T) -> Result<(), T> {
    queue
        .push(value)
        .map_err(|rtrb::PushError::Full(value)| value)
}

/// Queue a stream error for the update thread, counting it as dropped if the queue is full.
fn report_error(
    errors: &mut rtrb::Producer<StreamError>,
    dropped: &AtomicUsize,
    error: StreamError,
) {
    if errors.push(error).is_err() {
        dropped.fetch_add(1, Ordering::Relaxed);
    }
}

/// Queue a command for the audio callback, handing it back if it can't be delivered.
fn push_command<C>(commands: &mut rtrb::Producer<C>, command: C) -> Result<(), CommandError<C>> {
    if commands.is_abandoned() {
        return Err(CommandError::SendFailed(command));
    }

    commands
        .push(command)
        .map_err(|rtrb::PushError::Full(command)| CommandError::QueueFull(command))
}

impl<R> Clone for AudioLoopHandle<R>
where
    R: Runner,
{
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<R> Drop for AudioLoopHandleInner<R>
where
    R: Runner,
{
    fn drop(&mut self) {
        // Drop the stream outside the lock, which stops the audio callback
        let _lifecycle = self.shared.lifecycle.lock().unwrap();
        let stream = self.shared.take_stream(None);
        drop(stream);

        // Signal the update thread to exit
        self.thread_alive.store(false, Ordering::SeqCst);

        // Wake the update thread so it can exit
        if let Some(thread) = self.update_thread.lock().unwrap().take() {
            thread.unpark();
        }

        // Join the update thread
        if let Some(handle) = self.update_thread_handle.lock().unwrap().take() {
            let _ = handle.join();
        }
    }
}

/// A monotonic instant on the audio stream's own clock.
///
/// Not an absolute epoch — on some platforms it begins at zero when the stream is created — so it is
/// meaningful as a difference from another `StreamInstant`, not as a date. Each stream carries its
/// own origin: instants from two streams, or from either side of a restart, don't share a clock and
/// can't be compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StreamInstant {
    inner: cpal::StreamInstant,
}

impl StreamInstant {
    /// An instant `secs` seconds and `nanos` nanoseconds past the stream clock's origin.
    ///
    /// The origin is arbitrary, so this is mainly of use for building [`Timing`] values in tests.
    pub fn new(secs: u64, nanos: u32) -> Self {
        cpal::StreamInstant::new(secs, nanos).into()
    }

    /// The amount of time elapsed from an earlier instant to this one.
    ///
    /// Saturates to [`Duration::ZERO`] if `earlier` is actually later than `self`; use
    /// [`Self::checked_duration_since`] to tell that case apart from a genuine zero.
    pub fn duration_since(self, earlier: StreamInstant) -> Duration {
        self.checked_duration_since(earlier).unwrap_or_default()
    }

    /// The amount of time elapsed from an earlier instant to this one.
    ///
    /// Returns `None` if `earlier` is actually later than `self`.
    pub fn checked_duration_since(self, earlier: StreamInstant) -> Option<Duration> {
        self.inner.checked_duration_since(earlier.inner)
    }

    /// The instant `duration` after this one.
    ///
    /// Returns `None` if the result falls outside the range the clock can represent.
    pub fn checked_add(self, duration: Duration) -> Option<Self> {
        self.inner.checked_add(duration).map(Self::from)
    }

    /// The instant `duration` before this one.
    ///
    /// Returns `None` if the result falls outside the range the clock can represent.
    pub fn checked_sub(self, duration: Duration) -> Option<Self> {
        self.inner.checked_sub(duration).map(Self::from)
    }
}

impl From<cpal::StreamInstant> for StreamInstant {
    fn from(inner: cpal::StreamInstant) -> Self {
        Self { inner }
    }
}

/// Where a callback's buffer sits in time.
///
/// The frame index is the stream's own timeline: it starts at zero when the stream starts and counts
/// every frame handed to the runner, so a caller that needs to place events at absolute positions can
/// do so without keeping its own count. **It resets on restart** — `stop()` followed by `start()` is a
/// new timeline, not a continuation of the old one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Timing {
    /// Index of the first frame of this buffer, counted from the start of the stream.
    ///
    /// This counts frames the runner was handed, not frames the device consumed. The two agree until
    /// the stream drops a callback, after which the frame index trails the audio clock by the dropped
    /// frames for the rest of the stream. Use it to place events against one another, not to convert
    /// between frames and instants.
    pub frame: u64,

    /// The instant this callback was invoked.
    pub callback: StreamInstant,

    /// The predicted instant this buffer reaches the device.
    ///
    /// This, not [`Self::callback`], is the one to timestamp a sound against. But backends derive it
    /// from the latency the device reports rather than measure it, so it is a stable reference for
    /// *when* a buffer sounds relative to another, not an absolute measure of how late it sounds —
    /// that needs a round-trip calibration.
    ///
    /// It never decreases, but isn't strictly increasing: when latency drops mid-stream (e.g. the
    /// default device reroutes), it holds at its previous value until the clock catches up, so
    /// consecutive buffers can share the same instant.
    pub playback: StreamInstant,
}

/// The stream's frame timeline, advanced by every buffer the runner sees.
struct FrameClock {
    frame: u64,
}

impl FrameClock {
    fn new() -> Self {
        Self { frame: 0 }
    }

    /// The timing of a buffer of `frames`, advancing the clock past it.
    fn advance(&mut self, frames: usize, timestamp: cpal::OutputStreamTimestamp) -> Timing {
        let timing = Timing {
            frame: self.frame,
            callback: timestamp.callback.into(),
            playback: timestamp.playback.into(),
        };

        self.frame += frames as u64;

        timing
    }
}

/// A runner that processes audio and handles commands and updates
///
/// This trait is used to define the behavior of the audio loop.
/// It is responsible for processing audio, handling commands and sending
/// out updates in case the audio loop needs to communicate with the outside world.
///
/// [`Self::handle_command`] and [`Self::run`] are called from the audio callback, which runs at
/// real-time priority where the platform allows it, so neither may block, take locks, allocate or
/// free; any of these can make a buffer late and cause an audible dropout.
///
/// Both send updates through `on_update`, which hands an update back as `Err` when the update
/// queue is full (see [`Self::update_capacity`]). The runner decides what that means: keep the
/// latest value and send it with a later buffer, retry an event that must arrive, or drop it.
///
/// Values the runner no longer needs go through `on_retire` and are dropped on the update thread,
/// never by the runner itself. `on_retire` likewise hands a value back as `Err` when the garbage
/// queue is full (see [`Self::garbage_capacity`]), and the runner decides what to do with it.
pub trait Runner: Send {
    /// The type of commands that can be sent to the runner
    type Command: Send + 'static;

    /// The type of updates that can be sent out of the runner
    type Update: Send + 'static;

    /// The type of values the runner retires, to be dropped on the update thread
    type Garbage: Send + 'static;

    /// How many updates the runner may send between two drains by the update thread.
    ///
    /// Called once per stream in [`AudioLoopHandle::start`], before the runner moves into the audio
    /// callback, to size that stream's update queue; an update past it is handed back through
    /// `on_update`'s `Err`. A runner that sends nothing returns 0.
    fn update_capacity(&self) -> usize;

    /// How many values the runner may retire between two drains by the update thread.
    ///
    /// Called once per stream in [`AudioLoopHandle::start`], before the runner moves into the audio
    /// callback, to size that stream's garbage queue. A runner that never retires returns 0.
    fn garbage_capacity(&self) -> usize;

    /// Handle a command that was sent to the runner.
    ///
    /// Commands are drained just before the buffer that follows them is rendered, and carry no
    /// timing of their own; a command that has to sit somewhere on the stream's timeline should be
    /// stored here and applied in [`Self::run`], where [`Timing`] is available.
    fn handle_command(
        &mut self,
        command: Self::Command,
        on_update: impl FnMut(Self::Update) -> Result<(), Self::Update>,
        on_retire: impl FnMut(Self::Garbage) -> Result<(), Self::Garbage>,
    );

    /// Process audio and send out updates if need be.
    ///
    /// `timing` gives this buffer's position on the stream's timeline; see [`Timing`].
    fn run(
        &mut self,
        output: &mut [f32],
        layout: Layout,
        len: usize,
        timing: Timing,
        on_update: impl FnMut(Self::Update) -> Result<(), Self::Update>,
        on_retire: impl FnMut(Self::Garbage) -> Result<(), Self::Garbage>,
    );
}

/// An error that can occur when starting the audio loop
#[derive(Debug, Error)]
pub enum AudioLoopStartError {
    #[error("Audio loop is already running")]
    AlreadyRunning,

    #[error("Sample rate must be at least 1 Hz")]
    ZeroSampleRate,

    #[error("Failed to build audio stream")]
    BuildStream(#[source] StreamError),

    #[error("Failed to start audio stream")]
    PlayStream(#[source] StreamError),
}

/// An error that can occur when getting the running stream's buffer size
#[derive(Debug, Error)]
pub enum BufferSizeError {
    #[error("Audio loop is not running")]
    NotRunning,

    #[error("Failed to get the stream's buffer size")]
    Query(#[source] StreamError),
}

/// An error that can occur when sending a command
#[derive(Debug, Error)]
pub enum CommandError<C> {
    #[error("Audio loop is not running")]
    NotRunning(C),

    #[error("Failed to send command")]
    SendFailed(C),

    #[error("Command queue is full")]
    QueueFull(C),
}

pub struct Subscription(u64);

pub struct ErrorSubscription(u64);

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a cpal timestamp for driving [`FrameClock`] directly.
    fn timestamp(callback: StreamInstant, playback: StreamInstant) -> cpal::OutputStreamTimestamp {
        cpal::OutputStreamTimestamp {
            callback: callback.inner,
            playback: playback.inner,
        }
    }

    struct Silence;

    impl Runner for Silence {
        type Command = ();
        type Update = ();
        type Garbage = ();

        fn update_capacity(&self) -> usize {
            0
        }

        fn garbage_capacity(&self) -> usize {
            0
        }

        fn handle_command(
            &mut self,
            _: (),
            _: impl FnMut(()) -> Result<(), ()>,
            _: impl FnMut(()) -> Result<(), ()>,
        ) {
        }

        fn run(
            &mut self,
            _: &mut [f32],
            _: Layout,
            _: usize,
            _: Timing,
            _: impl FnMut(()) -> Result<(), ()>,
            _: impl FnMut(()) -> Result<(), ()>,
        ) {
        }
    }

    #[test]
    fn handle_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<AudioLoopHandle<Silence>>();
    }

    #[test]
    fn buffer_size_needs_a_running_stream() {
        let handle = AudioLoopHandle::<Silence>::new(QueueCapacities {
            commands: 1,
            errors: 1,
        });

        assert!(matches!(
            handle.buffer_size(),
            Err(BufferSizeError::NotRunning)
        ));
    }

    #[test]
    fn load_needs_a_running_stream() {
        let handle = AudioLoopHandle::<Silence>::new(QueueCapacities {
            commands: 1,
            errors: 1,
        });

        assert_eq!(handle.load(), None);
    }

    #[test]
    fn load_meter_starts_empty() {
        let load = LoadMeter::default().take(48_000);

        assert_eq!(load.busy, Duration::ZERO);
        assert_eq!(load.budget, Duration::ZERO);
        assert_eq!(load.peak, 0.0);
        assert_eq!(load.average(), None);
    }

    #[test]
    fn load_meter_sums_callbacks_and_keeps_the_peak() {
        // At 1 kHz a frame lasts 1 ms
        let meter = LoadMeter::default();
        meter.record(Duration::from_millis(1), 2, 1_000);
        meter.record(Duration::from_millis(3), 2, 1_000);

        let load = meter.take(1_000);
        assert_eq!(load.busy, Duration::from_millis(4));
        assert_eq!(load.budget, Duration::from_millis(4));
        assert_eq!(load.average(), Some(1.0));
        assert_eq!(load.peak, 1.5);
    }

    #[test]
    fn load_meter_take_resets() {
        let meter = LoadMeter::default();
        meter.record(Duration::from_millis(1), 2, 1_000);
        meter.take(1_000);

        assert_eq!(meter.take(1_000), LoadMeter::default().take(1_000));
    }

    #[test]
    fn load_meter_times_frames_at_the_rate() {
        let meter = LoadMeter::default();
        meter.record(Duration::from_millis(1), 48_000 + 24_000, 48_000);

        assert_eq!(meter.take(48_000).budget, Duration::from_millis(1_500));
    }

    #[test]
    fn load_meter_peak_is_finite_for_a_budget_under_a_nanosecond() {
        let meter = LoadMeter::default();
        meter.record(Duration::from_micros(1), 3, u32::MAX);

        assert!(meter.take(u32::MAX).peak.is_finite());
    }

    #[test]
    fn load_meter_loses_nothing_to_concurrent_takes() {
        const CALLBACKS: u64 = 100_000;
        let meter = Arc::new(LoadMeter::default());
        let done = Arc::new(AtomicBool::new(false));

        let writer = {
            let meter = Arc::clone(&meter);
            let done = Arc::clone(&done);
            thread::spawn(move || {
                for _ in 0..CALLBACKS {
                    meter.record(Duration::from_nanos(3), 5, 1_000);
                }
                done.store(true, Ordering::Release);
            })
        };

        let (mut busy, mut budget) = (Duration::ZERO, Duration::ZERO);
        loop {
            let finished = done.load(Ordering::Acquire);
            let load = meter.take(1_000);
            busy += load.busy;
            budget += load.budget;
            if finished {
                break;
            }
        }
        writer.join().unwrap();

        assert_eq!(busy, Duration::from_nanos(3 * CALLBACKS));
        assert_eq!(budget, Duration::from_millis(5 * CALLBACKS));
    }

    #[test]
    fn report_error_counts_errors_that_dont_fit() {
        let (mut errors, mut receiver) = RingBuffer::new(1);
        let dropped = AtomicUsize::new(0);

        report_error(
            &mut errors,
            &dropped,
            StreamError::new(StreamErrorKind::Xrun),
        );
        report_error(
            &mut errors,
            &dropped,
            StreamError::new(StreamErrorKind::Xrun),
        );
        report_error(
            &mut errors,
            &dropped,
            StreamError::new(StreamErrorKind::Xrun),
        );

        assert_eq!(dropped.load(Ordering::Relaxed), 2);
        assert_eq!(receiver.pop().map(|e| e.kind()), Ok(StreamErrorKind::Xrun));
        assert!(receiver.pop().is_err());
    }

    #[test]
    fn update_thread_delivers_errors_as_a_batch() {
        let handle = AudioLoopHandle::<Silence>::new(QueueCapacities {
            commands: 1,
            errors: 4,
        });
        let (batches_tx, batches_rx) = std::sync::mpsc::channel();
        let _subscription = handle.subscribe_errors(move |batch| {
            let kinds: Vec<_> = batch.errors.iter().map(|e| e.kind()).collect();
            batches_tx.send((batch.run, kinds, batch.dropped)).unwrap();
        });

        // Stand in for a running stream's error callback
        let (mut errors, receiver) = RingBuffer::new(4);
        let dropped = Arc::new(AtomicUsize::new(3));
        report_error(
            &mut errors,
            &dropped,
            StreamError::new(StreamErrorKind::Xrun),
        );
        report_error(
            &mut errors,
            &dropped,
            StreamError::new(StreamErrorKind::RealtimeDenied),
        );
        handle
            .inner
            .shared
            .error_receivers
            .lock()
            .unwrap()
            .push_back(ErrorReceiver {
                errors: receiver,
                dropped: Arc::clone(&dropped),
                run: RunId(5),
                generation: 0,
            });
        handle
            .inner
            .update_thread
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .unpark();

        let (run, kinds, batch_dropped) = batches_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(run, RunId(5));
        assert_eq!(
            kinds,
            [StreamErrorKind::Xrun, StreamErrorKind::RealtimeDenied]
        );
        assert_eq!(batch_dropped, 3);
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
    }

    /// A runner whose updates are numbers and whose garbage counts its drops.
    struct Counter;

    impl Runner for Counter {
        type Command = ();
        type Update = i32;
        type Garbage = Tracked;

        fn update_capacity(&self) -> usize {
            0
        }

        fn garbage_capacity(&self) -> usize {
            0
        }

        fn handle_command(
            &mut self,
            _: (),
            _: impl FnMut(i32) -> Result<(), i32>,
            _: impl FnMut(Tracked) -> Result<(), Tracked>,
        ) {
        }

        fn run(
            &mut self,
            _: &mut [f32],
            _: Layout,
            _: usize,
            _: Timing,
            _: impl FnMut(i32) -> Result<(), i32>,
            _: impl FnMut(Tracked) -> Result<(), Tracked>,
        ) {
        }
    }

    /// A retired value that records the thread of each drop.
    struct Tracked(Arc<Mutex<Vec<thread::ThreadId>>>);

    impl Drop for Tracked {
        fn drop(&mut self) {
            self.0.lock().unwrap().push(thread::current().id());
        }
    }

    /// Hand `shared` a garbage queue of `count` values tracked in `drops`; returns its producer.
    fn add_garbage_receiver(
        shared: &Shared<Counter>,
        drops: &Arc<Mutex<Vec<thread::ThreadId>>>,
        count: usize,
    ) -> rtrb::Producer<Tracked> {
        let (mut sender, receiver) = RingBuffer::new(4);
        for _ in 0..count {
            push_or_hand_back(&mut sender, Tracked(Arc::clone(drops)))
                .unwrap_or_else(|_| panic!("garbage queue full"));
        }
        shared
            .garbage_receivers
            .lock()
            .unwrap()
            .push_back(GarbageReceiver { garbage: receiver });
        sender
    }

    /// A `Shared` with nothing running, for driving [`Shared::pump`] directly.
    fn idle_shared<R: Runner>() -> Shared<R> {
        Shared {
            lifecycle: Mutex::new(0),
            stream: Mutex::new(None),
            update_receivers: Mutex::new(VecDeque::new()),
            error_receivers: Mutex::new(VecDeque::new()),
            garbage_receivers: Mutex::new(VecDeque::new()),
            subscribers: Mutex::new(SubscriptionMap::new()),
            error_subscribers: Mutex::new(SubscriptionMap::new()),
        }
    }

    /// Empty buffers for a single [`Shared::pump`].
    fn pump_buffers<U>() -> PumpBuffers<U> {
        PumpBuffers::new(&QueueCapacities {
            commands: 0,
            errors: 0,
        })
    }

    /// Hand `shared` an update queue of the given run holding `updates`.
    fn add_update_receiver(shared: &Shared<Counter>, run: RunId, updates: &[i32]) {
        let (mut sender, receiver) = RingBuffer::new(4);
        for &update in updates {
            sender.push(update).unwrap();
        }
        shared
            .update_receivers
            .lock()
            .unwrap()
            .push_back(UpdateReceiver {
                updates: receiver,
                run,
            });
    }

    /// Update batches as delivered, each as its run and updates.
    type RecordedUpdates = Arc<Mutex<Vec<(RunId, Vec<i32>)>>>;

    /// Record every update batch `shared` delivers.
    fn record_updates(shared: &Shared<Counter>) -> RecordedUpdates {
        let batches = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&batches);
        shared
            .subscribers
            .lock()
            .unwrap()
            .insert(Box::new(move |batch: &UpdateBatch<'_, i32>| {
                sink.lock()
                    .unwrap()
                    .push((batch.run, batch.updates.to_vec()));
            }));
        batches
    }

    #[test]
    fn update_batches_are_per_run_oldest_first() {
        let shared = idle_shared();
        let batches = record_updates(&shared);
        add_update_receiver(&shared, RunId(1), &[1, 2]);
        add_update_receiver(&shared, RunId(2), &[3]);

        shared.pump(&mut pump_buffers());

        assert_eq!(
            *batches.lock().unwrap(),
            [(RunId(1), vec![1, 2]), (RunId(2), vec![3])]
        );
    }

    #[test]
    fn a_receiver_with_nothing_to_deliver_produces_no_batch() {
        let shared = idle_shared();
        let batches = record_updates(&shared);
        add_update_receiver(&shared, RunId(1), &[]);
        add_update_receiver(&shared, RunId(2), &[3]);

        shared.pump(&mut pump_buffers());

        assert_eq!(*batches.lock().unwrap(), [(RunId(2), vec![3])]);
    }

    #[test]
    fn error_batches_are_per_run() {
        let shared = idle_shared::<Silence>();
        let batches = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&batches);
        shared
            .error_subscribers
            .lock()
            .unwrap()
            .insert(Box::new(move |batch: &ErrorBatch<'_>| {
                let kinds: Vec<_> = batch.errors.iter().map(|e| e.kind()).collect();
                sink.lock().unwrap().push((batch.run, kinds, batch.dropped));
            }));
        for (run, kind, dropped) in [
            (RunId(1), StreamErrorKind::Xrun, 2),
            (RunId(2), StreamErrorKind::RealtimeDenied, 5),
        ] {
            let (mut errors, receiver) = RingBuffer::new(4);
            errors.push(StreamError::new(kind)).unwrap();
            shared
                .error_receivers
                .lock()
                .unwrap()
                .push_back(ErrorReceiver {
                    errors: receiver,
                    dropped: Arc::new(AtomicUsize::new(dropped)),
                    run,
                    generation: run.0,
                });
        }

        shared.pump(&mut pump_buffers());

        assert_eq!(
            *batches.lock().unwrap(),
            [
                (RunId(1), vec![StreamErrorKind::Xrun], 2),
                (RunId(2), vec![StreamErrorKind::RealtimeDenied], 5),
            ]
        );
    }

    #[test]
    fn consume_queue_reads_everything_and_reports_a_gone_producer() {
        let (mut sender, mut receiver) = RingBuffer::new(4);
        sender.push(1).unwrap();
        sender.push(2).unwrap();
        let mut drained = Vec::new();

        assert!(!consume_queue(&mut receiver, |chunk| drained.extend(chunk)));
        sender.push(3).unwrap();
        drop(sender);
        assert!(consume_queue(&mut receiver, |chunk| drained.extend(chunk)));

        assert_eq!(drained, [1, 2, 3]);
    }

    #[test]
    fn errors_left_by_a_stopped_stream_are_still_delivered() {
        let shared = idle_shared::<Silence>();
        let batches = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&batches);
        shared
            .error_subscribers
            .lock()
            .unwrap()
            .insert(Box::new(move |batch: &ErrorBatch<'_>| {
                let kinds: Vec<_> = batch.errors.iter().map(|e| e.kind()).collect();
                sink.lock().unwrap().push((batch.run, kinds, batch.stopped));
            }));

        // A stream that reported a fatal error and is already gone
        let (mut errors, receiver) = RingBuffer::new(4);
        let dropped = Arc::new(AtomicUsize::new(0));
        report_error(
            &mut errors,
            &dropped,
            StreamError::new(StreamErrorKind::DeviceNotAvailable),
        );
        drop(errors);
        shared
            .error_receivers
            .lock()
            .unwrap()
            .push_back(ErrorReceiver {
                errors: receiver,
                dropped,
                run: RunId(3),
                generation: 7,
            });

        let stopped = shared.pump(&mut pump_buffers());

        assert!(!stopped, "no running stream of that generation to stop");
        assert_eq!(
            *batches.lock().unwrap(),
            [(RunId(3), vec![StreamErrorKind::DeviceNotAvailable], false)]
        );
        assert!(shared.error_receivers.lock().unwrap().is_empty());
    }

    #[test]
    fn only_errors_after_which_the_stream_cant_continue_stop_it() {
        assert!(stops_stream(StreamErrorKind::DeviceNotAvailable));
        assert!(stops_stream(StreamErrorKind::StreamInvalidated));
        assert!(!stops_stream(StreamErrorKind::Xrun));
        assert!(!stops_stream(StreamErrorKind::RealtimeDenied));
        assert!(!stops_stream(StreamErrorKind::DeviceChanged));
        assert!(!stops_stream(StreamErrorKind::BackendError));
        assert!(!stops_stream(StreamErrorKind::Other));
    }

    #[test]
    fn push_or_hand_back_hands_back_what_doesnt_fit() {
        let (mut queue, mut receiver) = RingBuffer::new(1);

        assert_eq!(push_or_hand_back(&mut queue, 1), Ok(()));
        assert_eq!(push_or_hand_back(&mut queue, 2), Err(2));

        assert_eq!(receiver.pop(), Ok(1));
        assert_eq!(push_or_hand_back(&mut queue, 3), Ok(()));
    }

    #[test]
    fn push_or_hand_back_hands_back_everything_at_zero_capacity() {
        let (mut queue, _receiver) = RingBuffer::new(0);

        assert_eq!(push_or_hand_back(&mut queue, 1), Err(1));
    }

    #[test]
    fn garbage_is_dropped_by_pump() {
        let shared = idle_shared();
        let drops = Arc::new(Mutex::new(Vec::new()));
        let sender = add_garbage_receiver(&shared, &drops, 3);

        shared.pump(&mut pump_buffers());
        assert_eq!(drops.lock().unwrap().len(), 3);
        assert_eq!(shared.garbage_receivers.lock().unwrap().len(), 1);

        drop(sender);
        shared.pump(&mut pump_buffers());
        assert!(shared.garbage_receivers.lock().unwrap().is_empty());
    }

    #[test]
    fn garbage_left_by_a_stopped_stream_is_still_dropped() {
        let shared = idle_shared();
        let drops = Arc::new(Mutex::new(Vec::new()));
        drop(add_garbage_receiver(&shared, &drops, 2));

        shared.pump(&mut pump_buffers());

        assert_eq!(drops.lock().unwrap().len(), 2);
        assert!(shared.garbage_receivers.lock().unwrap().is_empty());
    }

    #[test]
    fn garbage_is_dropped_after_updates_are_dispatched() {
        let shared = idle_shared();
        let drops = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::new(Mutex::new(Vec::new()));
        {
            let drops = Arc::clone(&drops);
            let seen = Arc::clone(&seen);
            shared
                .subscribers
                .lock()
                .unwrap()
                .insert(Box::new(move |_: &UpdateBatch<'_, i32>| {
                    seen.lock().unwrap().push(drops.lock().unwrap().len());
                }));
        }
        add_update_receiver(&shared, RunId(1), &[1]);
        let _sender = add_garbage_receiver(&shared, &drops, 2);

        shared.pump(&mut pump_buffers());

        assert_eq!(*seen.lock().unwrap(), [0]);
        assert_eq!(drops.lock().unwrap().len(), 2);
    }

    #[test]
    fn garbage_is_dropped_on_the_update_thread() {
        let handle = AudioLoopHandle::<Counter>::new(QueueCapacities {
            commands: 1,
            errors: 1,
        });
        let drops = Arc::new(Mutex::new(Vec::new()));
        let update_thread = handle.inner.update_thread.lock().unwrap().clone().unwrap();

        // Stand in for a running stream's audio callback
        let sender = add_garbage_receiver(&handle.inner.shared, &drops, 2);
        drop(sender);
        update_thread.unpark();

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while drops.lock().unwrap().len() < 2 {
            assert!(std::time::Instant::now() < deadline, "garbage not dropped");
            thread::yield_now();
        }
        assert!(
            drops
                .lock()
                .unwrap()
                .iter()
                .all(|&id| id == update_thread.id())
        );
        assert_ne!(update_thread.id(), thread::current().id());
    }

    #[test]
    fn push_command_queues_until_full() {
        let (mut commands, mut receiver) = RingBuffer::new(1);

        assert!(push_command(&mut commands, 1).is_ok());
        assert!(matches!(
            push_command(&mut commands, 2),
            Err(CommandError::QueueFull(2))
        ));

        assert_eq!(receiver.pop(), Ok(1));
        assert!(push_command(&mut commands, 3).is_ok());
    }

    #[test]
    fn push_command_fails_once_the_stream_is_gone() {
        let (mut commands, receiver) = RingBuffer::new(1);
        drop(receiver);

        assert!(matches!(
            push_command(&mut commands, 1),
            Err(CommandError::SendFailed(1))
        ));
    }

    #[test]
    fn duration_between_instants() {
        let start = StreamInstant::new(1, 0);
        let later = StreamInstant::new(1, 500_000_000);

        assert_eq!(later.duration_since(start), Duration::from_millis(500));
        assert_eq!(start.duration_since(later), Duration::ZERO);
    }

    #[test]
    fn checked_duration_between_instants() {
        let start = StreamInstant::new(1, 0);
        let later = StreamInstant::new(1, 500_000_000);

        assert_eq!(
            later.checked_duration_since(start),
            Some(Duration::from_millis(500))
        );
        assert_eq!(start.checked_duration_since(later), None);
    }

    #[test]
    fn offset_an_instant() {
        let instant = StreamInstant::new(1, 0);
        let buffer = Duration::from_millis(10);

        assert_eq!(
            instant.checked_add(buffer),
            Some(StreamInstant::new(1, 10_000_000))
        );
        assert_eq!(
            instant.checked_sub(buffer),
            Some(StreamInstant::new(0, 990_000_000))
        );
    }

    #[test]
    fn instants_order_by_time() {
        assert!(StreamInstant::new(1, 0) < StreamInstant::new(1, 1));
        assert!(StreamInstant::new(2, 0) > StreamInstant::new(1, 999_999_999));
    }

    #[test]
    fn frame_clock_starts_at_zero_and_advances_by_buffer() {
        let ts = timestamp(StreamInstant::new(1, 0), StreamInstant::new(1, 10_000_000));
        let mut clock = FrameClock::new();

        assert_eq!(clock.advance(512, ts).frame, 0);
        assert_eq!(clock.advance(512, ts).frame, 512);
        assert_eq!(clock.advance(512, ts).frame, 1024);
    }

    #[test]
    fn frame_clock_handles_varying_buffer_sizes() {
        let ts = timestamp(StreamInstant::new(1, 0), StreamInstant::new(1, 10_000_000));
        let mut clock = FrameClock::new();

        clock.advance(512, ts);
        assert_eq!(clock.advance(256, ts).frame, 512);
        assert_eq!(clock.advance(1024, ts).frame, 768);
        assert_eq!(clock.advance(0, ts).frame, 1792);
        assert_eq!(clock.advance(64, ts).frame, 1792);
    }

    #[test]
    fn frame_clock_passes_timestamps_through() {
        let callback = StreamInstant::new(1, 0);
        let playback = StreamInstant::new(1, 10_000_000);
        let mut clock = FrameClock::new();

        let timing = clock.advance(512, timestamp(callback, playback));

        assert_eq!(timing.callback, callback);
        assert_eq!(timing.playback, playback);
        assert_eq!(
            timing.playback.duration_since(timing.callback),
            Duration::from_millis(10)
        );
    }
}
