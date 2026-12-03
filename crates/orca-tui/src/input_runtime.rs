use std::error::Error as _;
use std::io;
use std::panic;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, Once};
use std::thread;
use std::time::Duration;

use crossbeam_channel as mpsc;
use orca_core::config::ThemeName;
use qwertty::{
    Event as QwerttyEvent, KittyKeyboardFlags, MouseMode, RestoreHandle, Rgb, TokioTerminalSession,
};
use tokio::sync::watch;

use crate::input_adapter::InputAdapter;
use crate::terminal_capabilities::{
    TerminalColorLevel, TerminalProfile, system_color_level, terminal_background_from_rgb,
};

const CAPABILITY_PROBE_TIMEOUT: Duration = Duration::from_millis(250);
const INPUT_CHANNEL_CAPACITY: usize = 256;
const FOCUS_CHANNEL_CAPACITY: usize = 8;
const STARTUP_CHANNEL_CAPACITY: usize = 1;

static PANIC_HOOK_INIT: Once = Once::new();
static ACTIVE_RESTORE_HANDLE: Mutex<Option<ActiveRestore>> = Mutex::new(None);
static TERMINAL_OWNER_ACTIVE: AtomicBool = AtomicBool::new(false);

struct ActiveRestore {
    handle: RestoreHandle,
    owner_thread: thread::ThreadId,
    input_thread: thread::ThreadId,
}

fn should_restore_for_panic(
    owner_thread: thread::ThreadId,
    input_thread: thread::ThreadId,
    panicking_thread: thread::ThreadId,
) -> bool {
    panicking_thread == owner_thread || panicking_thread == input_thread
}

struct TerminalOwnerLease;

impl TerminalOwnerLease {
    fn acquire() -> io::Result<Self> {
        if TERMINAL_OWNER_ACTIVE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "another TUI already owns the terminal",
            ));
        }
        Ok(Self)
    }
}

impl Drop for TerminalOwnerLease {
    fn drop(&mut self) {
        TERMINAL_OWNER_ACTIVE.store(false, Ordering::Release);
    }
}

enum StartupMessage {
    Ready(TerminalProfile),
    Failed {
        kind: io::ErrorKind,
        message: String,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct InputRuntimeOptions {
    pub(crate) theme: ThemeName,
    pub(crate) focus_events: bool,
}

impl From<ThemeName> for InputRuntimeOptions {
    fn from(theme: ThemeName) -> Self {
        Self {
            theme,
            focus_events: false,
        }
    }
}

/// The TUI's own handling of the end of a session, which the input runtime
/// defers to (unix; see `termination_signals`): SIGINT and SIGTERM are its
/// signal handler's to act on, through the renderer, and a terminal that
/// hung up is reported through `report_hangup` the way SIGHUP is, so that
/// the renderer quits the same way whichever it learns of first. Without it,
/// either ends input, and with it the TUI.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) struct TerminationTakeover {
    /// Reports a hangup; false when the report did not get through.
    pub(crate) report_hangup: Box<dyn FnOnce() -> bool + Send>,
}

pub(crate) enum InputControl {
    Suspend {
        acknowledge: tokio::sync::oneshot::Sender<()>,
    },
    Resumed,
}

pub(crate) struct DetachRequest {
    pub(crate) editor: crate::console::review::EditorCommand,
    pub(crate) finished: mpsc::Sender<Result<(), String>>,
}

struct InputEventSender {
    events: mpsc::Sender<crossterm::event::Event>,
    focus_events: Option<mpsc::Sender<crossterm::event::Event>>,
}

impl InputEventSender {
    fn with_focus(
        events: mpsc::Sender<crossterm::event::Event>,
        focus_events: mpsc::Sender<crossterm::event::Event>,
    ) -> Self {
        Self {
            events,
            focus_events: Some(focus_events),
        }
    }

    fn sender_for(
        &self,
        event: &crossterm::event::Event,
    ) -> &mpsc::Sender<crossterm::event::Event> {
        if matches!(
            event,
            crossterm::event::Event::FocusGained | crossterm::event::Event::FocusLost
        ) {
            self.focus_events.as_ref().unwrap_or(&self.events)
        } else {
            &self.events
        }
    }
}

impl From<mpsc::Sender<crossterm::event::Event>> for InputEventSender {
    fn from(events: mpsc::Sender<crossterm::event::Event>) -> Self {
        Self {
            events,
            focus_events: None,
        }
    }
}

pub(crate) struct InputRuntime {
    profile: TerminalProfile,
    events: mpsc::Receiver<crossterm::event::Event>,
    focus_events: mpsc::Receiver<crossterm::event::Event>,
    controls: mpsc::Receiver<InputControl>,
    detach: tokio::sync::mpsc::Sender<DetachRequest>,
    stop_tx: Option<watch::Sender<bool>>,
    join: Option<thread::JoinHandle<io::Result<()>>>,
    owner_lease: Option<TerminalOwnerLease>,
}

impl InputRuntime {
    pub(crate) fn start(
        options: InputRuntimeOptions,
        takeover: Option<TerminationTakeover>,
    ) -> io::Result<Self> {
        let owner_lease = TerminalOwnerLease::acquire()?;
        let owner_thread = thread::current().id();

        let color_level = system_color_level();
        let (event_tx, events) = mpsc::bounded(INPUT_CHANNEL_CAPACITY);
        let (focus_tx, focus_events) = mpsc::bounded(FOCUS_CHANNEL_CAPACITY);
        let (control_tx, controls) = mpsc::bounded(1);
        let (detach, detach_rx) = tokio::sync::mpsc::channel(1);
        let (startup_tx, startup_rx) = mpsc::bounded(STARTUP_CHANNEL_CAPACITY);
        let (stop_tx, stop_rx) = watch::channel(false);
        let join = match thread::Builder::new()
            .name("orca-tui-input".to_string())
            .spawn(move || {
                input_thread(
                    options,
                    color_level,
                    startup_tx,
                    InputEventSender::with_focus(event_tx, focus_tx),
                    control_tx,
                    detach_rx,
                    stop_rx,
                    owner_thread,
                    takeover,
                )
            }) {
            Ok(join) => join,
            Err(error) => return Err(error),
        };

        match startup_rx.recv() {
            Ok(StartupMessage::Ready(profile)) => Ok(Self {
                profile,
                events,
                focus_events,
                controls,
                detach,
                stop_tx: Some(stop_tx),
                join: Some(join),
                owner_lease: Some(owner_lease),
            }),
            Ok(StartupMessage::Failed { kind, message }) => {
                let _ = join.join();
                Err(io::Error::new(kind, message))
            }
            Err(_) => {
                let thread_error = match join.join() {
                    Ok(result) => result.err(),
                    Err(_) => Some(io::Error::other("terminal input thread panicked")),
                };
                Err(thread_error.unwrap_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "terminal input thread exited before startup completed",
                    )
                }))
            }
        }
    }

    pub(crate) const fn profile(&self) -> TerminalProfile {
        self.profile
    }

    pub(crate) fn events(&self) -> &mpsc::Receiver<crossterm::event::Event> {
        &self.events
    }

    pub(crate) fn focus_events(&self) -> &mpsc::Receiver<crossterm::event::Event> {
        &self.focus_events
    }

    pub(crate) fn controls(&self) -> &mpsc::Receiver<InputControl> {
        &self.controls
    }

    pub(crate) fn detach(&self) -> &tokio::sync::mpsc::Sender<DetachRequest> {
        &self.detach
    }

    pub(crate) fn finish(&mut self) -> io::Result<()> {
        if let Some(stop_tx) = self.stop_tx.take() {
            let _ = stop_tx.send(true);
        }
        let result = if let Some(join) = self.join.take() {
            match join.join() {
                Ok(result) => result,
                Err(_) => Err(io::Error::other("terminal input thread panicked")),
            }
        } else {
            Ok(())
        };
        self.owner_lease.take();
        result
    }

    #[cfg(test)]
    fn from_parts_for_test(
        profile: TerminalProfile,
        events: mpsc::Receiver<crossterm::event::Event>,
        controls: mpsc::Receiver<InputControl>,
        stop_tx: watch::Sender<bool>,
        join: thread::JoinHandle<io::Result<()>>,
    ) -> Self {
        let (_focus_tx, focus_events) = mpsc::bounded(1);
        Self {
            profile,
            events,
            focus_events,
            controls,
            detach: tokio::sync::mpsc::channel(1).0,
            stop_tx: Some(stop_tx),
            join: Some(join),
            owner_lease: Some(TerminalOwnerLease),
        }
    }
}

impl Drop for InputRuntime {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

#[allow(clippy::too_many_arguments)]
fn input_thread(
    options: InputRuntimeOptions,
    color_level: TerminalColorLevel,
    startup_tx: mpsc::Sender<StartupMessage>,
    event_tx: InputEventSender,
    control_tx: mpsc::Sender<InputControl>,
    detach_rx: tokio::sync::mpsc::Receiver<DetachRequest>,
    stop_rx: watch::Receiver<bool>,
    owner_thread: thread::ThreadId,
    takeover: Option<TerminationTakeover>,
) -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        let (driver, restore_handle) = match QwerttyDriver::open() {
            Ok(driver) => driver,
            Err(error) => {
                let _ = startup_tx.send(StartupMessage::Failed {
                    kind: error.kind(),
                    message: error.to_string(),
                });
                return Err(error);
            }
        };
        let _restore_registration = RestoreRegistration::install(restore_handle, owner_thread)?;
        drive_terminal(
            driver,
            options,
            color_level,
            startup_tx,
            event_tx,
            control_tx,
            Some(detach_rx),
            stop_rx,
            takeover,
        )
        .await
    })
}

struct RestoreRegistration;

impl RestoreRegistration {
    fn install(handle: RestoreHandle, owner_thread: thread::ThreadId) -> io::Result<Self> {
        PANIC_HOOK_INIT.call_once(|| {
            let previous = panic::take_hook();
            panic::set_hook(Box::new(move |info| {
                if let Ok(slot) = ACTIVE_RESTORE_HANDLE.try_lock()
                    && let Some(active) = slot.as_ref()
                    && should_restore_for_panic(
                        active.owner_thread,
                        active.input_thread,
                        thread::current().id(),
                    )
                {
                    let _ = active.handle.restore();
                    crate::stderr_capture::restore_for_panic();
                }
                previous(info);
            }));
        });
        let mut slot = ACTIVE_RESTORE_HANDLE
            .lock()
            .map_err(|_| io::Error::other("terminal restore registry is poisoned"))?;
        if slot.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "terminal restore handle is already registered",
            ));
        }
        *slot = Some(ActiveRestore {
            handle,
            owner_thread,
            input_thread: thread::current().id(),
        });
        Ok(Self)
    }
}

impl Drop for RestoreRegistration {
    fn drop(&mut self) {
        if let Ok(mut slot) = ACTIVE_RESTORE_HANDLE.lock() {
            *slot = None;
        }
    }
}

/// Puts back what the terminal session entered (raw mode, the alternate
/// screen, mouse reporting, bracketed paste, focus events, keyboard
/// enhancement) for an exit that cannot wait for its own teardown. Like the
/// panic hook, it goes through the session's restore handle, which writes
/// straight to the terminal; it waits for no lock, ignores every failure,
/// and does nothing once the session has put the terminal back itself.
#[cfg(unix)]
pub(crate) fn restore_terminal_now() {
    if let Ok(slot) = ACTIVE_RESTORE_HANDLE.try_lock()
        && let Some(active) = slot.as_ref()
    {
        let _ = active.handle.restore();
    }
}

/// qwertty reads the terminal through `dup`s of it that every spawned child
/// would otherwise inherit, holding the terminal open past the session: a
/// detached subagent worker kept a finished TUI's terminal alive this way.
/// Failing to mark them only risks that leak, so it is not an error.
fn keep_terminal_out_of_children() {
    let _ = orca_platform::terminal::keep_terminal_descriptors_out_of_children();
}

struct QwerttyDriver {
    session: TokioTerminalSession,
    signals: qwertty::SignalStream,
    #[cfg(windows)]
    editor_signal: Option<qwertty::Result<qwertty::TerminalSignal>>,
    #[cfg(unix)]
    resizes: qwertty::ResizeStream,
}

impl QwerttyDriver {
    fn open() -> io::Result<(Self, RestoreHandle)> {
        let session = TokioTerminalSession::open().map_err(qwertty_error)?;
        let restore_handle = session.restore_handle();
        let signals = session.signals().map_err(qwertty_error)?;
        #[cfg(unix)]
        let resizes = session.resize_stream().map_err(qwertty_error)?;
        keep_terminal_out_of_children();
        Ok((
            Self {
                session,
                signals,
                #[cfg(windows)]
                editor_signal: None,
                #[cfg(unix)]
                resizes,
            },
            restore_handle,
        ))
    }
}

#[derive(Clone, Debug)]
enum TerminalActivity {
    Event(QwerttyEvent),
    Suspend,
    Continue,
    Terminate,
    Ignore,
}

trait TerminalDriver: Sized {
    async fn probe_background(&mut self, timeout: Duration) -> io::Result<Option<Rgb>>;
    async fn enter_alternate_screen(&mut self) -> io::Result<()>;
    async fn enable_mouse(&mut self) -> io::Result<()>;
    async fn enable_bracketed_paste(&mut self) -> io::Result<()>;
    async fn enable_focus_events(&mut self) -> io::Result<()>;
    async fn push_keyboard_flags(&mut self) -> io::Result<()>;
    async fn next_activity(&mut self) -> io::Result<TerminalActivity>;
    async fn suspend(&mut self) -> io::Result<()>;
    async fn resume(&mut self) -> io::Result<()>;
    async fn detach(&mut self, request: DetachRequest) {
        let _ = request
            .finished
            .send(Err("The terminal cannot start an editor.".into()));
    }
    async fn leave(self) -> io::Result<()>;
}

impl TerminalDriver for QwerttyDriver {
    async fn probe_background(&mut self, timeout: Duration) -> io::Result<Option<Rgb>> {
        self.session
            .probe_capabilities(timeout)
            .await
            .map(|capabilities| capabilities.background_color.value_copied())
            .map_err(qwertty_error)
    }

    async fn enter_alternate_screen(&mut self) -> io::Result<()> {
        self.session
            .enter_alternate_screen()
            .await
            .map_err(qwertty_error)
    }

    async fn enable_mouse(&mut self) -> io::Result<()> {
        self.session
            .enable_mouse(MouseMode::ButtonEvent)
            .await
            .map_err(qwertty_error)
    }

    async fn enable_bracketed_paste(&mut self) -> io::Result<()> {
        self.session
            .enable_bracketed_paste()
            .await
            .map_err(qwertty_error)
    }

    async fn enable_focus_events(&mut self) -> io::Result<()> {
        self.session
            .enable_focus_events()
            .await
            .map_err(qwertty_error)
    }

    async fn push_keyboard_flags(&mut self) -> io::Result<()> {
        let flags = KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES
            .union(KittyKeyboardFlags::REPORT_EVENT_TYPES)
            .union(KittyKeyboardFlags::REPORT_ALTERNATE_KEYS);
        self.session
            .push_kitty_keyboard(flags)
            .await
            .map_err(qwertty_error)
    }

    async fn next_activity(&mut self) -> io::Result<TerminalActivity> {
        #[cfg(unix)]
        {
            tokio::select! {
                biased;
                signal = self.signals.next() => {
                    signal.map(terminal_signal_activity).map_err(qwertty_error)
                }
                resize = self.resizes.next_resize() => {
                    resize
                        .map(QwerttyEvent::Resize)
                        .map(TerminalActivity::Event)
                        .map_err(qwertty_error)
                }
                event = self.session.next_event() => {
                    event.map(TerminalActivity::Event).map_err(qwertty_error)
                },
            }
        }
        #[cfg(windows)]
        {
            if let Some(signal) = self.editor_signal.take() {
                return signal.map(terminal_signal_activity).map_err(qwertty_error);
            }
            tokio::select! {
                biased;
                signal = self.signals.next() => {
                    signal.map(terminal_signal_activity).map_err(qwertty_error)
                }
                event = self.session.next_event() => {
                    event.map(TerminalActivity::Event).map_err(qwertty_error)
                }
            }
        }
    }

    async fn suspend(&mut self) -> io::Result<()> {
        // qwertty stops the process group with SIGTSTP, which the listener
        // its signal stream installed catches too: tokio never gives a signal
        // back its default disposition. The process then never stopped, and
        // each SIGTSTP it caught asked for another suspend, over and over.
        // SIGTSTP stops it now, and the listener is back once SIGCONT has
        // continued it.
        #[cfg(unix)]
        let _stops = SignalDisposition::take(libc::SIGTSTP, libc::SIG_DFL)?;
        self.session.suspend().await.map_err(|error| match error {
            // No job-control shell would continue it.
            error @ qwertty::Error::DegenerateProcessGroup { .. } => {
                io::Error::new(io::ErrorKind::Unsupported, error)
            }
            error => qwertty_error(error),
        })
    }

    async fn resume(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        {
            let resumed = self.session.resume(false).await.map_err(qwertty_error);
            // Resuming re-registers the reader on a fresh duplicate.
            keep_terminal_out_of_children();
            resumed
        }
        #[cfg(windows)]
        {
            Ok(())
        }
    }

    async fn detach(&mut self, request: DetachRequest) {
        let DetachRequest { editor, finished } = request;
        let editor_name = editor.name().to_owned();
        let result = self
            .session
            .run_detached(|| {
                // The editor shares the terminal's foreground process group. A caught
                // signal resets on exec, so job-control signals reach the editor
                // without being queued for Orca.
                #[cfg(unix)]
                let _interrupt = SignalDisposition::take(
                    libc::SIGINT,
                    editor_signal_noop as *const () as libc::sighandler_t,
                )
                .map_err(|error| format!("Could not start {editor_name}: {error}"))?;
                #[cfg(unix)]
                let _stop = SignalDisposition::take(
                    libc::SIGTSTP,
                    editor_continue_job as *const () as libc::sighandler_t,
                )
                .map_err(|error| format!("Could not start {editor_name}: {error}"))?;
                editor.run()
            })
            .await;
        #[cfg(windows)]
        {
            use std::future::Future;
            use std::task::{Context, Poll, Waker};

            self.editor_signal = editor_signal(|| {
                let mut next = std::pin::pin!(self.signals.next());
                match next.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
                    Poll::Ready(signal) => Some(signal),
                    Poll::Pending => None,
                }
            });
        }
        keep_terminal_out_of_children();
        let result = result
            .map_err(|error| format!("Could not start {editor_name}: {error}"))
            .and_then(|result| result);
        let _ = finished.send(result);
    }

    async fn leave(self) -> io::Result<()> {
        self.session.leave().await.map_err(qwertty_error)
    }
}

#[cfg(any(windows, test))]
fn editor_signal<T>(
    mut next: impl FnMut() -> Option<Result<qwertty::TerminalSignal, T>>,
) -> Option<Result<qwertty::TerminalSignal, T>> {
    loop {
        match next()? {
            Ok(qwertty::TerminalSignal::Interrupt) => {}
            signal => return Some(signal),
        }
    }
}

fn terminal_signal_activity(signal: qwertty::TerminalSignal) -> TerminalActivity {
    match signal {
        qwertty::TerminalSignal::Suspend => TerminalActivity::Suspend,
        qwertty::TerminalSignal::Continue => TerminalActivity::Continue,
        qwertty::TerminalSignal::Terminate | qwertty::TerminalSignal::Interrupt => {
            TerminalActivity::Terminate
        }
        _ => TerminalActivity::Ignore,
    }
}

/// Whether `error`, from reading or leaving the terminal, says it hung up:
/// its input ended, or a read or a write failed with EIO, as both do on a
/// terminal whose other end closed (Linux reads with EIO, macOS with an end
/// of input).
#[cfg(unix)]
fn terminal_hung_up(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::UnexpectedEof || error.raw_os_error() == Some(libc::EIO) {
        return true;
    }
    let mut source = error
        .get_ref()
        .map(|inner| inner as &(dyn std::error::Error + 'static));
    while let Some(current) = source {
        if current
            .downcast_ref::<io::Error>()
            .and_then(io::Error::raw_os_error)
            == Some(libc::EIO)
        {
            return true;
        }
        source = current.source();
    }
    false
}

/// Only the unix TUI takes the end of a session over.
#[cfg(not(unix))]
fn terminal_hung_up(_error: &io::Error) -> bool {
    false
}

#[cfg(unix)]
extern "C" fn editor_signal_noop(_: libc::c_int) {}

#[cfg(unix)]
extern "C" fn editor_continue_job(_: libc::c_int) {
    // A wrapper can catch the stop while its editor stops. Continue the
    // foreground group even when waiting on the wrapper cannot see the stop.
    // SAFETY: kill is signal-safe, and group 0 is Orca's foreground job.
    unsafe { libc::kill(0, libc::SIGCONT) };
}

/// Installs a signal disposition until dropped, then restores the previous one.
#[cfg(unix)]
struct SignalDisposition {
    signal: libc::c_int,
    previous: libc::sigaction,
}

#[cfg(unix)]
impl SignalDisposition {
    fn take(signal: libc::c_int, handler: libc::sighandler_t) -> io::Result<Self> {
        // SAFETY: zero initializes the flags and empty mask. The handler is a
        // signal function, or the platform's default disposition constant.
        let mut disposition: libc::sigaction = unsafe { std::mem::zeroed() };
        disposition.sa_sigaction = handler;
        let mut previous: libc::sigaction = unsafe { std::mem::zeroed() };
        // SAFETY: both point to sigaction values this function owns.
        if unsafe { libc::sigaction(signal, &disposition, &mut previous) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { signal, previous })
    }
}

#[cfg(unix)]
impl Drop for SignalDisposition {
    fn drop(&mut self) {
        // SAFETY: `previous` is what sigaction gave back for this signal.
        unsafe { libc::sigaction(self.signal, &self.previous, std::ptr::null_mut()) };
    }
}

fn qwertty_error(error: qwertty::Error) -> io::Error {
    let kind = error
        .source()
        .and_then(|source| source.downcast_ref::<io::Error>())
        .map_or(io::ErrorKind::Other, io::Error::kind);
    io::Error::new(kind, error)
}

#[allow(clippy::too_many_arguments)]
async fn drive_terminal<D: TerminalDriver>(
    mut driver: D,
    options: impl Into<InputRuntimeOptions>,
    color_level: TerminalColorLevel,
    startup_tx: mpsc::Sender<StartupMessage>,
    event_tx: impl Into<InputEventSender>,
    control_tx: mpsc::Sender<InputControl>,
    mut detach_rx: Option<tokio::sync::mpsc::Receiver<DetachRequest>>,
    mut stop_rx: watch::Receiver<bool>,
    takeover: Option<TerminationTakeover>,
) -> io::Result<()> {
    let options = options.into();
    let background = if options.theme == ThemeName::Auto {
        match driver.probe_background(CAPABILITY_PROBE_TIMEOUT).await {
            Ok(background) => background,
            Err(error) => {
                return fail_startup(driver, startup_tx, error).await;
            }
        }
    } else {
        None
    };

    if let Err(error) = driver.enter_alternate_screen().await {
        return fail_startup(driver, startup_tx, error).await;
    }
    if let Err(error) = driver.enable_mouse().await {
        return fail_startup(driver, startup_tx, error).await;
    }
    if let Err(error) = driver.enable_bracketed_paste().await {
        return fail_startup(driver, startup_tx, error).await;
    }
    if options.focus_events
        && let Err(error) = driver.enable_focus_events().await
    {
        return fail_startup(driver, startup_tx, error).await;
    }
    if let Err(error) = driver.push_keyboard_flags().await {
        return fail_startup(driver, startup_tx, error).await;
    }

    let profile = TerminalProfile {
        background: terminal_background_from_rgb(options.theme, background),
        color_level,
    };
    if startup_tx.send(StartupMessage::Ready(profile)).is_err() {
        return finish_driver(
            driver,
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "TUI startup receiver closed",
            )),
        )
        .await;
    }

    let mut adapter = InputAdapter::default();
    let mut event_tx = Some(event_tx.into());
    let mut control_tx = Some(control_tx);
    let taken_over = takeover.is_some();
    let mut report_hangup = takeover.map(|takeover| takeover.report_hangup);
    let mut wait_for_main_teardown = false;
    let mut hung_up = false;
    let mut suspended = false;
    let operation = loop {
        tokio::select! {
            biased;
            changed = stop_rx.changed() => {
                match changed {
                    Ok(()) if *stop_rx.borrow() => break Ok(()),
                    Ok(()) => {}
                    Err(_) => break Ok(()),
                }
            }
            request = async {
                match &mut detach_rx {
                    Some(receiver) => receiver.recv().await,
                    None => std::future::pending().await,
                }
            }, if !suspended => {
                if let Some(request) = request {
                    driver.detach(request).await;
                    adapter = InputAdapter::default();
                } else {
                    detach_rx = None;
                }
            }
            activity = driver.next_activity() => {
                let activity = match activity {
                    Ok(activity) => activity,
                    // The terminal hung up: reported the way SIGHUP is.
                    Err(error) if report_hangup.is_some() && terminal_hung_up(&error) => {
                        if report_hangup.take().is_some_and(|report| report()) {
                            hung_up = true;
                            break Ok(());
                        }
                        // The report did not get through: input ends, which
                        // ends the TUI, as without the takeover.
                        wait_for_main_teardown = true;
                        break Err(error);
                    }
                    Err(error) => {
                        wait_for_main_teardown = true;
                        break Err(error);
                    }
                };
                match activity {
                    TerminalActivity::Event(event) => {
                        if let Some(event) = adapter.adapt(event) {
                            let sender = event_tx
                                .as_ref()
                                .expect("event sender is live")
                                .sender_for(&event);
                            if !send_event_until_stopped(
                                sender,
                                event,
                                &mut stop_rx,
                            )
                            .await
                            {
                                break Ok(());
                            }
                        }
                    }
                    TerminalActivity::Suspend => {
                        let (acknowledge, acknowledged) = tokio::sync::oneshot::channel();
                        if !send_control_until_stopped(
                            control_tx.as_ref().expect("control sender is live"),
                            InputControl::Suspend { acknowledge },
                            &mut stop_rx,
                        )
                        .await
                        {
                            break Ok(());
                        }
                        tokio::select! {
                            biased;
                            changed = stop_rx.changed() => {
                                match changed {
                                    Ok(()) if *stop_rx.borrow() => break Ok(()),
                                    Ok(()) => continue,
                                    Err(_) => break Ok(()),
                                }
                            }
                            acknowledged = acknowledged => {
                                if acknowledged.is_err() {
                                    wait_for_main_teardown = true;
                                    break Err(io::Error::new(
                                        io::ErrorKind::BrokenPipe,
                                        "TUI suspend acknowledgement closed",
                                    ));
                                }
                            }
                        }
                        match driver.suspend().await {
                            Ok(()) => suspended = true,
                            // Nothing to stop under, as for a session leader
                            // with no job-control shell: the TUI comes back.
                            Err(error) if error.kind() == io::ErrorKind::Unsupported => {
                                if let Err(error) = driver.resume().await {
                                    wait_for_main_teardown = true;
                                    break Err(error);
                                }
                                if !send_control_until_stopped(
                                    control_tx.as_ref().expect("control sender is live"),
                                    InputControl::Resumed,
                                    &mut stop_rx,
                                )
                                .await
                                {
                                    break Ok(());
                                }
                            }
                            Err(error) => {
                                wait_for_main_teardown = true;
                                break Err(error);
                            }
                        }
                    }
                    TerminalActivity::Continue if suspended => {
                        if let Err(error) = driver.resume().await {
                            wait_for_main_teardown = true;
                            break Err(error);
                        }
                        suspended = false;
                        if !send_control_until_stopped(
                            control_tx.as_ref().expect("control sender is live"),
                            InputControl::Resumed,
                            &mut stop_rx,
                        )
                        .await
                        {
                            break Ok(());
                        }
                    }
                    TerminalActivity::Continue => {}
                    // SIGINT or SIGTERM, which the TUI's own handler quits on
                    // through the renderer: input that ended would race it.
                    TerminalActivity::Terminate if taken_over => {}
                    TerminalActivity::Terminate => {
                        wait_for_main_teardown = true;
                        break Ok(());
                    }
                    TerminalActivity::Ignore => {}
                }
            }
        }
    };

    if hung_up {
        // Input stays open: ended, it would race the report, on which the
        // renderer quits and then stops it.
        wait_for_stop(&mut stop_rx).await;
    }
    if wait_for_main_teardown {
        event_tx.take();
        control_tx.take();
        wait_for_stop(&mut stop_rx).await;
    }
    let leave = driver.leave().await;
    // With the end of the session taken over, a terminal that hung up has
    // nothing left to put back: failing to is no failure of the session.
    let leave = match leave {
        Err(error) if taken_over && terminal_hung_up(&error) => Ok(()),
        leave => leave,
    };
    operation.and(leave)
}

async fn wait_for_stop(stop_rx: &mut watch::Receiver<bool>) {
    while !*stop_rx.borrow() {
        if stop_rx.changed().await.is_err() {
            break;
        }
    }
}

async fn fail_startup<D: TerminalDriver>(
    driver: D,
    startup_tx: mpsc::Sender<StartupMessage>,
    error: io::Error,
) -> io::Result<()> {
    let kind = error.kind();
    let message = error.to_string();
    let result = finish_driver(driver, Err(error)).await;
    let _ = startup_tx.send(StartupMessage::Failed { kind, message });
    result
}

async fn finish_driver<D: TerminalDriver>(driver: D, operation: io::Result<()>) -> io::Result<()> {
    let leave = driver.leave().await;
    operation.and(leave)
}

async fn send_event_until_stopped(
    sender: &mpsc::Sender<crossterm::event::Event>,
    mut event: crossterm::event::Event,
    stop_rx: &mut watch::Receiver<bool>,
) -> bool {
    loop {
        match sender.try_send(event) {
            Ok(()) => return true,
            Err(mpsc::TrySendError::Disconnected(_)) => return false,
            Err(mpsc::TrySendError::Full(returned)) => event = returned,
        }

        tokio::select! {
            biased;
            changed = stop_rx.changed() => {
                match changed {
                    Ok(()) if *stop_rx.borrow() => return false,
                    Ok(()) => {}
                    Err(_) => return false,
                }
            }
            () = tokio::time::sleep(Duration::from_millis(1)) => {}
        }
    }
}

async fn send_control_until_stopped(
    sender: &mpsc::Sender<InputControl>,
    mut control: InputControl,
    stop_rx: &mut watch::Receiver<bool>,
) -> bool {
    loop {
        match sender.try_send(control) {
            Ok(()) => return true,
            Err(mpsc::TrySendError::Disconnected(_)) => return false,
            Err(mpsc::TrySendError::Full(returned)) => control = returned,
        }

        tokio::select! {
            biased;
            changed = stop_rx.changed() => {
                match changed {
                    Ok(()) if *stop_rx.borrow() => return false,
                    Ok(()) => {}
                    Err(_) => return false,
                }
            }
            () = tokio::time::sleep(Duration::from_millis(1)) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn editor_interrupts_are_drained_but_console_close_is_delivered() {
        use qwertty::TerminalSignal::{Interrupt, Terminate};

        let mut queued = [Ok::<_, ()>(Interrupt), Ok(Interrupt), Ok(Terminate)].into_iter();
        assert!(matches!(
            super::editor_signal(|| queued.next()),
            Some(Ok(Terminate))
        ));
        assert!(queued.next().is_none());
        let mut queued = [Ok::<_, ()>(Interrupt)].into_iter();
        assert!(super::editor_signal(|| queued.next()).is_none());
    }

    use std::collections::VecDeque;
    use std::io;
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex};
    use std::thread::ThreadId;
    use std::time::Duration;

    use crossbeam_channel as mpsc;
    use orca_core::config::ThemeName;
    use qwertty::{Event, Key, KeyEvent, Rgb};
    use tokio::sync::watch;

    use super::{
        InputControl, InputRuntimeOptions, StartupMessage, TERMINAL_OWNER_ACTIVE, TerminalActivity,
        TerminalDriver, drive_terminal, should_restore_for_panic,
    };
    use crate::terminal_capabilities::{TerminalBackground, TerminalColorLevel};

    static OWNER_TEST_LOCK: Mutex<()> = Mutex::new(());

    struct FakeDriver {
        calls: Arc<Mutex<Vec<&'static str>>>,
        background: Option<Rgb>,
        activities: VecDeque<TerminalActivity>,
        fail_at: Option<&'static str>,
        /// Once its activities are read, its input ends, and leaving it
        /// fails with EIO, as a terminal's does once its other end closed.
        hung_up: bool,
        /// Its suspend is refused, as a session leader's is: no job-control
        /// shell would continue it.
        refuses_suspend: bool,
    }

    impl FakeDriver {
        fn new(
            calls: Arc<Mutex<Vec<&'static str>>>,
            background: Option<Rgb>,
            events: impl IntoIterator<Item = Event>,
        ) -> Self {
            Self {
                calls,
                background,
                activities: events.into_iter().map(TerminalActivity::Event).collect(),
                fail_at: None,
                hung_up: false,
                refuses_suspend: false,
            }
        }

        fn with_activities(
            calls: Arc<Mutex<Vec<&'static str>>>,
            activities: impl IntoIterator<Item = TerminalActivity>,
        ) -> Self {
            Self {
                calls,
                background: None,
                activities: activities.into_iter().collect(),
                fail_at: None,
                hung_up: false,
                refuses_suspend: false,
            }
        }

        fn refusing_suspend(mut self) -> Self {
            self.refuses_suspend = true;
            self
        }

        fn failing(mut self, operation: &'static str) -> Self {
            self.fail_at = Some(operation);
            self
        }

        #[cfg(unix)]
        fn hanging_up(mut self) -> Self {
            self.hung_up = true;
            self
        }

        fn record(&self, operation: &'static str) -> io::Result<()> {
            self.calls.lock().expect("calls lock").push(operation);
            if self.fail_at == Some(operation) {
                Err(io::Error::other(format!("{operation} failed")))
            } else {
                Ok(())
            }
        }
    }

    impl TerminalDriver for FakeDriver {
        async fn probe_background(&mut self, _timeout: Duration) -> io::Result<Option<Rgb>> {
            self.record("probe")?;
            Ok(self.background)
        }

        async fn enter_alternate_screen(&mut self) -> io::Result<()> {
            self.record("alternate")
        }

        async fn enable_mouse(&mut self) -> io::Result<()> {
            self.record("mouse")
        }

        async fn enable_bracketed_paste(&mut self) -> io::Result<()> {
            self.record("paste")
        }

        async fn enable_focus_events(&mut self) -> io::Result<()> {
            self.record("focus")
        }

        async fn push_keyboard_flags(&mut self) -> io::Result<()> {
            self.record("keyboard")
        }

        async fn next_activity(&mut self) -> io::Result<TerminalActivity> {
            self.record("read")?;
            if let Some(activity) = self.activities.pop_front() {
                Ok(activity)
            } else if self.hung_up {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "terminal input closed",
                ))
            } else {
                std::future::pending().await
            }
        }

        async fn suspend(&mut self) -> io::Result<()> {
            self.record("suspend")?;
            if self.refuses_suspend {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "no job-control shell to resume it",
                ));
            }
            Ok(())
        }

        async fn resume(&mut self) -> io::Result<()> {
            self.record("resume")
        }

        async fn leave(self) -> io::Result<()> {
            self.record("leave")?;
            if self.hung_up {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            Ok(())
        }
    }

    /// What the TUI's own termination handling gives the input runtime,
    /// counting the hangups it reports.
    fn takeover() -> (super::TerminationTakeover, mpsc::Receiver<()>) {
        let (reported_tx, reported) = mpsc::unbounded();
        let takeover = super::TerminationTakeover {
            report_hangup: Box::new(move || reported_tx.send(()).is_ok()),
        };
        (takeover, reported)
    }

    fn light_background() -> Option<Rgb> {
        Some(Rgb::new(255, 255, 255))
    }

    async fn wait_for_startup(receiver: &mpsc::Receiver<StartupMessage>) -> StartupMessage {
        for _ in 0..100 {
            if let Ok(message) = receiver.try_recv() {
                return message;
            }
            tokio::task::yield_now().await;
        }
        panic!("startup message was not sent");
    }

    async fn wait_for_control(receiver: &mpsc::Receiver<InputControl>) -> InputControl {
        for _ in 0..100 {
            if let Ok(control) = receiver.try_recv() {
                return control;
            }
            tokio::task::yield_now().await;
        }
        panic!("control message was not sent");
    }

    #[test]
    fn auto_probe_precedes_modes_ready_reads_and_leave() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(async {
                let calls = Arc::new(Mutex::new(Vec::new()));
                let driver = FakeDriver::new(Arc::clone(&calls), light_background(), []);
                let (startup_tx, startup_rx) = mpsc::bounded(1);
                let (event_tx, _event_rx) = mpsc::bounded(4);
                let (control_tx, _control_rx) = mpsc::bounded(1);
                let (stop_tx, stop_rx) = watch::channel(false);

                let task = tokio::spawn(drive_terminal(
                    driver,
                    ThemeName::Auto,
                    TerminalColorLevel::Ansi256,
                    startup_tx,
                    event_tx,
                    control_tx,
                    None,
                    stop_rx,
                    None,
                ));
                let StartupMessage::Ready(profile) = wait_for_startup(&startup_rx).await else {
                    panic!("expected ready startup message");
                };
                assert_eq!(profile.background, TerminalBackground::Light);
                assert_eq!(profile.color_level, TerminalColorLevel::Ansi256);
                stop_tx.send(true).expect("stop receiver alive");
                task.await.expect("driver task").expect("clean stop");

                assert_eq!(
                    *calls.lock().expect("calls lock"),
                    [
                        "probe",
                        "alternate",
                        "mouse",
                        "paste",
                        "keyboard",
                        "read",
                        "leave"
                    ]
                );
            });
    }

    #[test]
    fn explicit_theme_skips_probe_but_keeps_mode_order() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(async {
                let calls = Arc::new(Mutex::new(Vec::new()));
                let driver = FakeDriver::new(Arc::clone(&calls), light_background(), []);
                let (startup_tx, startup_rx) = mpsc::bounded(1);
                let (event_tx, _event_rx) = mpsc::bounded(4);
                let (control_tx, _control_rx) = mpsc::bounded(1);
                let (stop_tx, stop_rx) = watch::channel(false);

                let task = tokio::spawn(drive_terminal(
                    driver,
                    ThemeName::Light,
                    TerminalColorLevel::TrueColor,
                    startup_tx,
                    event_tx,
                    control_tx,
                    None,
                    stop_rx,
                    None,
                ));
                assert!(matches!(
                    wait_for_startup(&startup_rx).await,
                    StartupMessage::Ready(_)
                ));
                stop_tx.send(true).expect("stop receiver alive");
                task.await.expect("driver task").expect("clean stop");

                assert_eq!(
                    *calls.lock().expect("calls lock"),
                    ["alternate", "mouse", "paste", "keyboard", "read", "leave"]
                );
            });
    }

    #[test]
    fn focus_events_are_enabled_only_when_requested_before_keyboard_flags() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(async {
                for (focus_events, expected) in [
                    (
                        true,
                        vec![
                            "alternate",
                            "mouse",
                            "paste",
                            "focus",
                            "keyboard",
                            "read",
                            "leave",
                        ],
                    ),
                    (
                        false,
                        vec!["alternate", "mouse", "paste", "keyboard", "read", "leave"],
                    ),
                ] {
                    let calls = Arc::new(Mutex::new(Vec::new()));
                    let driver = FakeDriver::new(Arc::clone(&calls), None, []);
                    let (startup_tx, startup_rx) = mpsc::bounded(1);
                    let (event_tx, _event_rx) = mpsc::bounded(1);
                    let (control_tx, _control_rx) = mpsc::bounded(1);
                    let (stop_tx, stop_rx) = watch::channel(false);

                    let task = tokio::spawn(drive_terminal(
                        driver,
                        InputRuntimeOptions {
                            theme: ThemeName::Dark,
                            focus_events,
                        },
                        TerminalColorLevel::TrueColor,
                        startup_tx,
                        event_tx,
                        control_tx,
                        None,
                        stop_rx,
                        None,
                    ));
                    let _ = wait_for_startup(&startup_rx).await;
                    stop_tx.send(true).expect("stop receiver alive");
                    task.await.expect("driver task").expect("clean stop");

                    assert_eq!(*calls.lock().expect("calls lock"), expected);
                }
            });
    }

    #[test]
    fn full_mailbox_never_blocks_stop_or_leave() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(async {
                let calls = Arc::new(Mutex::new(Vec::new()));
                let events = [
                    Event::Key(KeyEvent::new(Key::Char('a'))),
                    Event::Key(KeyEvent::new(Key::Char('b'))),
                ];
                let driver = FakeDriver::new(Arc::clone(&calls), None, events);
                let (startup_tx, startup_rx) = mpsc::bounded(1);
                let (event_tx, event_rx) = mpsc::bounded(1);
                let (control_tx, _control_rx) = mpsc::bounded(1);
                let (stop_tx, stop_rx) = watch::channel(false);

                let task = tokio::spawn(drive_terminal(
                    driver,
                    ThemeName::Dark,
                    TerminalColorLevel::TrueColor,
                    startup_tx,
                    event_tx,
                    control_tx,
                    None,
                    stop_rx,
                    None,
                ));
                let _ = wait_for_startup(&startup_rx).await;
                for _ in 0..100 {
                    if event_rx.len() == 1
                        && calls
                            .lock()
                            .expect("calls lock")
                            .iter()
                            .filter(|call| **call == "read")
                            .count()
                            >= 2
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
                stop_tx.send(true).expect("stop receiver alive");
                tokio::time::timeout(Duration::from_secs(1), task)
                    .await
                    .expect("stop must not deadlock")
                    .expect("driver task")
                    .expect("clean stop");

                assert_eq!(calls.lock().expect("calls lock").last(), Some(&"leave"));
            });
    }

    #[test]
    fn full_control_mailbox_never_blocks_stop_or_leave() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(async {
                let calls = Arc::new(Mutex::new(Vec::new()));
                let driver =
                    FakeDriver::with_activities(Arc::clone(&calls), [TerminalActivity::Suspend]);
                let (startup_tx, startup_rx) = mpsc::bounded(1);
                let (event_tx, _event_rx) = mpsc::bounded(1);
                let (control_tx, control_rx) = mpsc::bounded(1);
                control_tx
                    .send(InputControl::Resumed)
                    .expect("control receiver alive");
                let (stop_tx, stop_rx) = watch::channel(false);

                let task = tokio::spawn(drive_terminal(
                    driver,
                    ThemeName::Dark,
                    TerminalColorLevel::TrueColor,
                    startup_tx,
                    event_tx,
                    control_tx,
                    None,
                    stop_rx,
                    None,
                ));
                let _ = wait_for_startup(&startup_rx).await;
                for _ in 0..100 {
                    if calls.lock().expect("calls lock").contains(&"read") {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
                stop_tx.send(true).expect("stop receiver alive");
                tokio::time::timeout(Duration::from_secs(1), task)
                    .await
                    .expect("stop must interrupt a full control mailbox")
                    .expect("driver task")
                    .expect("clean stop");

                drop(control_rx);
                assert_eq!(calls.lock().expect("calls lock").last(), Some(&"leave"));
            });
    }

    #[test]
    fn startup_failure_is_reported_and_still_leaves() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(async {
                let calls = Arc::new(Mutex::new(Vec::new()));
                let driver = FakeDriver::new(Arc::clone(&calls), None, []).failing("mouse");
                let (startup_tx, startup_rx) = mpsc::bounded(1);
                let (event_tx, _event_rx) = mpsc::bounded(1);
                let (control_tx, _control_rx) = mpsc::bounded(1);
                let (_stop_tx, stop_rx) = watch::channel(false);

                let error = drive_terminal(
                    driver,
                    ThemeName::Dark,
                    TerminalColorLevel::TrueColor,
                    startup_tx,
                    event_tx,
                    control_tx,
                    None,
                    stop_rx,
                    None,
                )
                .await
                .expect_err("mode failure should fail startup");
                assert_eq!(error.to_string(), "mouse failed");
                assert!(matches!(
                    startup_rx.recv().expect("startup error"),
                    StartupMessage::Failed { .. }
                ));
                assert_eq!(
                    *calls.lock().expect("calls lock"),
                    ["alternate", "mouse", "leave"]
                );
            });
    }

    #[test]
    fn terminal_signals_suspend_resume_and_terminate_through_qwertty() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(async {
                let calls = Arc::new(Mutex::new(Vec::new()));
                let driver = FakeDriver::with_activities(
                    Arc::clone(&calls),
                    [
                        TerminalActivity::Suspend,
                        TerminalActivity::Continue,
                        TerminalActivity::Terminate,
                    ],
                );
                let (startup_tx, startup_rx) = mpsc::bounded(1);
                let (event_tx, event_rx) = mpsc::bounded(1);
                let (control_tx, control_rx) = mpsc::bounded(1);
                let (stop_tx, stop_rx) = watch::channel(false);

                let task = tokio::spawn(drive_terminal(
                    driver,
                    ThemeName::Dark,
                    TerminalColorLevel::TrueColor,
                    startup_tx,
                    event_tx,
                    control_tx,
                    None,
                    stop_rx,
                    None,
                ));
                assert!(matches!(
                    wait_for_startup(&startup_rx).await,
                    StartupMessage::Ready(_)
                ));
                let InputControl::Suspend { acknowledge } = wait_for_control(&control_rx).await
                else {
                    panic!("expected suspend control");
                };
                acknowledge.send(()).expect("acknowledge suspend");
                assert!(matches!(
                    wait_for_control(&control_rx).await,
                    InputControl::Resumed
                ));
                for _ in 0..100 {
                    if matches!(event_rx.try_recv(), Err(mpsc::TryRecvError::Disconnected)) {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
                assert!(matches!(
                    event_rx.try_recv(),
                    Err(mpsc::TryRecvError::Disconnected)
                ));
                stop_tx.send(true).expect("stop receiver alive");
                task.await.expect("driver task").expect("clean signal exit");

                assert_eq!(
                    *calls.lock().expect("calls lock"),
                    [
                        "alternate",
                        "mouse",
                        "paste",
                        "keyboard",
                        "read",
                        "suspend",
                        "read",
                        "resume",
                        "read",
                        "leave"
                    ]
                );
            });
    }

    /// A suspend with no job-control shell to stop under, as for a session
    /// leader, is refused: the TUI comes straight back instead of ending.
    #[test]
    fn a_refused_suspend_resumes_the_tui_at_once() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(async {
                let calls = Arc::new(Mutex::new(Vec::new()));
                let driver = FakeDriver::with_activities(
                    Arc::clone(&calls),
                    [TerminalActivity::Suspend, TerminalActivity::Terminate],
                )
                .refusing_suspend();
                let (startup_tx, startup_rx) = mpsc::bounded(1);
                let (event_tx, event_rx) = mpsc::bounded(1);
                let (control_tx, control_rx) = mpsc::bounded(1);
                let (stop_tx, stop_rx) = watch::channel(false);

                let task = tokio::spawn(drive_terminal(
                    driver,
                    ThemeName::Dark,
                    TerminalColorLevel::TrueColor,
                    startup_tx,
                    event_tx,
                    control_tx,
                    None,
                    stop_rx,
                    None,
                ));
                assert!(matches!(
                    wait_for_startup(&startup_rx).await,
                    StartupMessage::Ready(_)
                ));
                let InputControl::Suspend { acknowledge } = wait_for_control(&control_rx).await
                else {
                    panic!("expected suspend control");
                };
                acknowledge.send(()).expect("acknowledge suspend");
                assert!(matches!(
                    wait_for_control(&control_rx).await,
                    InputControl::Resumed
                ));
                for _ in 0..100 {
                    if matches!(event_rx.try_recv(), Err(mpsc::TryRecvError::Disconnected)) {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
                stop_tx.send(true).expect("stop receiver alive");
                task.await.expect("driver task").expect("clean signal exit");

                assert_eq!(
                    *calls.lock().expect("calls lock"),
                    [
                        "alternate",
                        "mouse",
                        "paste",
                        "keyboard",
                        "read",
                        "suspend",
                        "resume",
                        "read",
                        "leave"
                    ]
                );
            });
    }

    /// With the TUI's own handler in charge of SIGINT and SIGTERM, qwertty's
    /// report of them ends nothing here: the handler quits through the
    /// renderer, which input that ended would race.
    #[test]
    fn taken_over_sigint_and_sigterm_leave_input_open() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(async {
                let calls = Arc::new(Mutex::new(Vec::new()));
                let driver =
                    FakeDriver::with_activities(Arc::clone(&calls), [TerminalActivity::Terminate]);
                let (startup_tx, startup_rx) = mpsc::bounded(1);
                let (event_tx, event_rx) = mpsc::bounded(1);
                let (control_tx, control_rx) = mpsc::bounded(1);
                let (stop_tx, stop_rx) = watch::channel(false);
                let (takeover, hangups) = takeover();

                let task = tokio::spawn(drive_terminal(
                    driver,
                    ThemeName::Dark,
                    TerminalColorLevel::TrueColor,
                    startup_tx,
                    event_tx,
                    control_tx,
                    None,
                    stop_rx,
                    Some(takeover),
                ));
                let _ = wait_for_startup(&startup_rx).await;
                // Reading again after the signal: it was passed over.
                for _ in 0..100 {
                    if calls
                        .lock()
                        .expect("calls lock")
                        .iter()
                        .filter(|call| **call == "read")
                        .count()
                        >= 2
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
                assert!(matches!(
                    event_rx.try_recv(),
                    Err(mpsc::TryRecvError::Empty)
                ));
                assert!(matches!(
                    control_rx.try_recv(),
                    Err(mpsc::TryRecvError::Empty)
                ));
                stop_tx.send(true).expect("stop receiver alive");
                task.await.expect("driver task").expect("clean stop");

                assert!(hangups.try_recv().is_err());
                assert_eq!(
                    *calls.lock().expect("calls lock"),
                    [
                        "alternate",
                        "mouse",
                        "paste",
                        "keyboard",
                        "read",
                        "read",
                        "leave"
                    ]
                );
            });
    }

    /// A terminal that hung up is reported, the way SIGHUP is, and input
    /// stays open until the renderer, quitting on that report, stops it:
    /// whichever comes first, the hangup or its signal, the TUI quits the
    /// same way. Nothing is left to put back in that terminal, so leaving
    /// it is no failure.
    #[cfg(unix)]
    #[test]
    fn a_terminal_that_hung_up_is_reported_with_input_left_open() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(async {
                let calls = Arc::new(Mutex::new(Vec::new()));
                let driver = FakeDriver::new(Arc::clone(&calls), None, []).hanging_up();
                let (startup_tx, startup_rx) = mpsc::bounded(1);
                let (event_tx, event_rx) = mpsc::bounded(1);
                let (control_tx, control_rx) = mpsc::bounded(1);
                let (stop_tx, stop_rx) = watch::channel(false);
                let (takeover, hangups) = takeover();

                let task = tokio::spawn(drive_terminal(
                    driver,
                    ThemeName::Dark,
                    TerminalColorLevel::TrueColor,
                    startup_tx,
                    event_tx,
                    control_tx,
                    None,
                    stop_rx,
                    Some(takeover),
                ));
                let _ = wait_for_startup(&startup_rx).await;
                for _ in 0..100 {
                    if hangups.try_recv().is_ok() {
                        break;
                    }
                    tokio::task::yield_now().await;
                    assert!(!task.is_finished(), "input ended without stopping");
                }
                assert!(calls.lock().expect("calls lock").contains(&"read"));
                assert!(matches!(
                    event_rx.try_recv(),
                    Err(mpsc::TryRecvError::Empty)
                ));
                assert!(matches!(
                    control_rx.try_recv(),
                    Err(mpsc::TryRecvError::Empty)
                ));
                assert!(!task.is_finished(), "input ended without stopping");
                stop_tx.send(true).expect("stop receiver alive");
                task.await
                    .expect("driver task")
                    .expect("a terminal that hung up is no failure");

                assert_eq!(
                    *calls.lock().expect("calls lock"),
                    ["alternate", "mouse", "paste", "keyboard", "read", "leave"]
                );
            });
    }

    /// Should the report not get through (the renderer's mailbox stayed
    /// full, or the renderer is gone), input ends as it does without the
    /// takeover, which ends the TUI: left open, it would keep a TUI with no
    /// terminal running with nothing to end it.
    #[cfg(unix)]
    #[test]
    fn a_hangup_that_cannot_be_reported_ends_input_as_before() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(async {
                let calls = Arc::new(Mutex::new(Vec::new()));
                let driver = FakeDriver::new(Arc::clone(&calls), None, []).hanging_up();
                let (startup_tx, startup_rx) = mpsc::bounded(1);
                let (event_tx, event_rx) = mpsc::bounded(1);
                let (control_tx, _control_rx) = mpsc::bounded(1);
                let (stop_tx, stop_rx) = watch::channel(false);
                let undelivered = super::TerminationTakeover {
                    report_hangup: Box::new(|| false),
                };

                let task = tokio::spawn(drive_terminal(
                    driver,
                    ThemeName::Dark,
                    TerminalColorLevel::TrueColor,
                    startup_tx,
                    event_tx,
                    control_tx,
                    None,
                    stop_rx,
                    Some(undelivered),
                ));
                let _ = wait_for_startup(&startup_rx).await;
                for _ in 0..100 {
                    if matches!(event_rx.try_recv(), Err(mpsc::TryRecvError::Disconnected)) {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
                assert!(
                    matches!(event_rx.try_recv(), Err(mpsc::TryRecvError::Disconnected)),
                    "input stayed open after a hangup it could not report"
                );
                stop_tx.send(true).expect("stop receiver alive");
                let error = task
                    .await
                    .expect("driver task")
                    .expect_err("input that ended says why");
                assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
            });
    }

    #[cfg(unix)]
    #[test]
    fn a_hangup_is_an_end_of_input_or_an_eio_however_wrapped() {
        #[derive(Debug)]
        struct Wrapped(io::Error);
        impl std::fmt::Display for Wrapped {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(formatter, "write terminal: {}", self.0)
            }
        }
        impl std::error::Error for Wrapped {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }
        let eio = || io::Error::from_raw_os_error(libc::EIO);

        assert!(super::terminal_hung_up(&io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "terminal input closed before another event was available",
        )));
        assert!(super::terminal_hung_up(&eio()));
        assert!(super::terminal_hung_up(&io::Error::other(Wrapped(eio()))));
        assert!(!super::terminal_hung_up(&io::Error::other("leave failed")));
        assert!(!super::terminal_hung_up(&io::Error::other(Wrapped(
            io::Error::from_raw_os_error(libc::EBADF)
        ))));
    }

    #[test]
    fn closed_startup_receiver_still_leaves() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(async {
                let calls = Arc::new(Mutex::new(Vec::new()));
                let driver = FakeDriver::new(Arc::clone(&calls), None, []);
                let (startup_tx, startup_rx) = mpsc::bounded(1);
                drop(startup_rx);
                let (event_tx, _event_rx) = mpsc::bounded(1);
                let (control_tx, _control_rx) = mpsc::bounded(1);
                let (_stop_tx, stop_rx) = watch::channel(false);

                let error = drive_terminal(
                    driver,
                    ThemeName::Dark,
                    TerminalColorLevel::TrueColor,
                    startup_tx,
                    event_tx,
                    control_tx,
                    None,
                    stop_rx,
                    None,
                )
                .await
                .expect_err("closed startup receiver should stop the driver");
                assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
                assert_eq!(
                    *calls.lock().expect("calls lock"),
                    ["alternate", "mouse", "paste", "keyboard", "leave"]
                );
            });
    }

    #[test]
    fn input_runtime_finish_and_drop_signal_and_join_once() {
        let _owner_guard = OWNER_TEST_LOCK.lock().expect("owner test lock");
        for explicit_finish in [true, false] {
            let (stop_tx, mut stop_rx) = watch::channel(false);
            let joined = Arc::new(Mutex::new(0));
            let thread_joined = Arc::clone(&joined);
            let join = std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("test runtime");
                runtime.block_on(async {
                    stop_rx.changed().await.expect("stop sender alive");
                    assert!(*stop_rx.borrow());
                });
                *thread_joined.lock().expect("join count lock") += 1;
                Ok(())
            });
            let (_event_tx, event_rx) = mpsc::bounded(1);
            let (_control_tx, control_rx) = mpsc::bounded(1);
            let mut runtime = super::InputRuntime::from_parts_for_test(
                super::TerminalProfile {
                    background: TerminalBackground::Unknown,
                    color_level: TerminalColorLevel::TrueColor,
                },
                event_rx,
                control_rx,
                stop_tx,
                join,
            );

            if explicit_finish {
                runtime.finish().expect("finish should join");
                runtime.finish().expect("second finish is idempotent");
            } else {
                drop(runtime);
            }
            assert_eq!(*joined.lock().expect("join count lock"), 1);
        }
    }

    #[test]
    fn input_runtime_thread_panic_releases_global_ownership() {
        let _owner_guard = OWNER_TEST_LOCK.lock().expect("owner test lock");
        TERMINAL_OWNER_ACTIVE.store(true, Ordering::Release);
        let (stop_tx, _stop_rx) = watch::channel(false);
        let (_event_tx, event_rx) = mpsc::bounded(1);
        let (_control_tx, control_rx) = mpsc::bounded(1);
        let join = std::thread::spawn(|| -> io::Result<()> {
            panic!("simulated input thread panic");
        });
        let mut runtime = super::InputRuntime::from_parts_for_test(
            super::TerminalProfile {
                background: TerminalBackground::Unknown,
                color_level: TerminalColorLevel::TrueColor,
            },
            event_rx,
            control_rx,
            stop_tx,
            join,
        );

        let error = runtime.finish().expect_err("thread panic must be reported");
        assert_eq!(error.to_string(), "terminal input thread panicked");
        assert!(!TERMINAL_OWNER_ACTIVE.load(Ordering::Acquire));
    }

    #[test]
    fn finished_runtime_drop_does_not_release_a_replacement_owner() {
        let _owner_guard = OWNER_TEST_LOCK.lock().expect("owner test lock");
        TERMINAL_OWNER_ACTIVE.store(true, Ordering::Release);
        let (stop_tx, _stop_rx) = watch::channel(false);
        let (_event_tx, event_rx) = mpsc::bounded(1);
        let (_control_tx, control_rx) = mpsc::bounded(1);
        let join = std::thread::spawn(|| Ok(()));
        let mut old_runtime = super::InputRuntime::from_parts_for_test(
            super::TerminalProfile {
                background: TerminalBackground::Unknown,
                color_level: TerminalColorLevel::TrueColor,
            },
            event_rx,
            control_rx,
            stop_tx,
            join,
        );

        old_runtime.finish().expect("old runtime should finish");
        assert!(!TERMINAL_OWNER_ACTIVE.load(Ordering::Acquire));
        assert!(
            TERMINAL_OWNER_ACTIVE
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok(),
            "replacement owner should acquire the terminal"
        );

        drop(old_runtime);
        assert!(
            TERMINAL_OWNER_ACTIVE.load(Ordering::Acquire),
            "dropping the finished old runtime must not clear the replacement owner"
        );
        TERMINAL_OWNER_ACTIVE.store(false, Ordering::Release);
    }

    #[test]
    fn panic_restore_is_scoped_to_terminal_owner_threads() {
        let owner = std::thread::current().id();
        let input = std::thread::spawn(|| std::thread::current().id())
            .join()
            .expect("input thread id");
        let worker = std::thread::spawn(|| std::thread::current().id())
            .join()
            .expect("worker thread id");

        assert!(should_restore_for_panic(owner, input, owner));
        assert!(should_restore_for_panic(owner, input, input));
        assert!(!should_restore_for_panic(owner, input, worker));

        let _: [ThreadId; 3] = [owner, input, worker];
    }
}
