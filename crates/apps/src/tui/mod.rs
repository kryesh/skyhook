//! The terminal UI: one or more sessions of a product, opened and read through the
//! display interface.
mod app;
pub(crate) use app::StartOn;
mod backend;
mod colors;
mod commands;
mod composer;
mod editor;
mod format;
mod frames;
mod markdown;
mod model;
mod render;
mod shell;
mod theme;
pub use theme::{Color, Look, Palette, SyntaxPalette, Theme};
mod tool_view;
mod viewport;
mod wrapping;

use crate::args::{ProductArgs, SourceArgs};
use crate::tether::{Mode, Opened};
use app::App;
use crossterm::{
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, EventStream,
    },
    execute, queue,
    terminal::{
        BeginSynchronizedUpdate, EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
        disable_raw_mode, enable_raw_mode,
    },
};
use futures_util::{Stream, StreamExt};
use skyhook::launch::request::{ExecutionRequest, InitialInput};
use skyhook::product::Product;
use skyhook_display::config::delegation::ModelChoice;
use skyhook_display::config::mode::ModeName;
use skyhook_display::product::Profile;
use skyhook_display::tool::policy::ModeCapabilities;
use skyhook_display::{Attendance, Opening};
use skyhook_link::stop::{Asked, StopRequests};
use std::{
    io::{self, IsTerminal, Write},
    task::Poll,
    time::Duration,
};
use tokio::{sync::mpsc, time::Instant};

/// The period of toasts, prompt cleanup and animation.
const TICK: Duration = Duration::from_millis(100);

/// The terminal while the TUI owns it. Every exit path (the end of `run`, an error
/// unwinding it, the panic hook) restores it through [`restore`](Self::restore),
/// which runs once whichever comes first.
struct TerminalGuard;

/// Whether the terminal still needs restoring.
static ENTERED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        let guard = Self;
        ENTERED.store(true, std::sync::atomic::Ordering::SeqCst);
        enable_raw_mode()?;
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste
        )?;
        Ok(guard)
    }

    /// Hand the terminal back. Reporting stops first, then input already queued
    /// (mouse reports the terminal sent meanwhile) is discarded, so none of it
    /// reaches the shell once raw mode ends.
    fn restore() {
        if !ENTERED.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let _ = execute!(
            io::stdout(),
            DisableMouseCapture,
            DisableBracketedPaste,
            EndSynchronizedUpdate,
            LeaveAlternateScreen,
            crossterm::cursor::Show
        );
        discard_input();
        let _ = disable_raw_mode();
    }
}
impl Drop for TerminalGuard {
    fn drop(&mut self) {
        Self::restore();
    }
}

/// Drop input the terminal sent that nothing read yet.
fn discard_input() {
    // SAFETY: tcflush takes a descriptor and a queue selector and touches no memory.
    unsafe {
        libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH);
    }
}

/// Refuse to start without an interactive terminal on stdin and stdout.
fn check_terminal(profile: &Profile) -> Result<(), String> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(format!(
            "{} requires an interactive terminal. Run {} in a terminal; redirected input/output is not supported.",
            profile.display_name,
            profile.name()
        ));
    }
    Ok(())
}

/// A session in the terminal, with its first input and the product's options. The terminal
/// always runs in a configured mode; an explicit name may be one only the resumed session
/// still knows.
pub struct InteractiveRequest<A> {
    pub(crate) config: SourceArgs,
    pub(crate) execution: ExecutionRequest,
    /// What a new session starts on, and a resumed one is switched to.
    pub(crate) choice: Option<ModelChoice>,
    pub(crate) mode: Option<ModeName>,
    /// What each session the terminal creates blocks.
    pub(crate) blocked: ModeCapabilities,
    pub(crate) input: Option<InitialInput>,
    pub(crate) options: A,
}

/// Refuse a non-terminal, configure `product` for `request` as `mode` says,
/// then run the terminal until the user quits: with `look`, or with the simple one
/// beside its placeholder on a terminal that says it does not keep 24-bit colour.
pub async fn run<P: Product<Launch: Default + Sync> + Clone>(
    product: &P,
    request: InteractiveRequest<impl ProductArgs<P::Launch>>,
    look: Look,
    mode: &Mode,
) -> Result<(), Box<dyn std::error::Error>> {
    let InteractiveRequest {
        config,
        execution: request,
        choice: named,
        mode: explicit,
        blocked,
        input: initial_input,
        options,
    } = request;
    let profile = product.profile();
    check_terminal(&profile)?;
    let opened = mode.open(product, options, (&config, &request));
    let Opened {
        sessions: launched,
        workspace,
        rooting,
        warnings,
        mut lost,
        unopened,
    } = opened.await?;
    let name = profile.host.clone();
    let sessions = launched.inspect_err(|_| unshown(&name, &warnings))?;
    let (tx, rx) = mpsc::unbounded_channel();
    // The terminal runs on what the command line names: a new session starts on it,
    // and a resumed one is switched to it as it opens, or with the next work its root
    // takes if a turn is running. An explicit mode outranks the one a resumed session was
    // last in.
    let choice = named.clone();
    let mut signals = StopRequests::watch(Asked::TERMINAL)?;
    let started = async {
        let errors = tx.clone();
        let failed = move |error| {
            let _ = errors.send(app::Work::Toast(format!(
                "Could not save preferences: {error}"
            )));
        };
        let (drafts, (prefs, unreadable)) = tokio::join!(
            app::Drafts::ask(&sessions, &name, blocked, (rooting.clone(), &workspace)),
            crate::state::Prefs::load(&sessions, &workspace, &name, &rooting, failed),
        );
        let drafts = drafts.map_err(|refusal| unopened(&name, refusal))?;
        let start = StartOn::offered(&drafts.catalog().catalog, choice, explicit.as_ref())?;
        let observation = match request.resume {
            Some(session) => {
                let opening = Opening::resume(session, Attendance::Attended);
                let choice = named.clone();
                Some(app::PreparedObservation::open(&sessions, opening, choice).await?)
            }
            None => None,
        };
        let (prefs, workspace) = (std::rc::Rc::new(prefs), workspace.into());
        let mut app = App::new(observation, sessions.clone(), workspace, prefs, drafts, tx);
        app.start_on(start);
        Ok::<_, Box<dyn std::error::Error>>((app, unreadable))
    };
    let (mut app, unreadable) = match signals.unless(started).await {
        Ok(Ok(app)) => app,
        left => {
            // What this process roots stops as it leaves; a view of a session rooted
            // elsewhere was only left.
            signals.then_exit(format!("{name}: asked again to stop; exiting at once"));
            sessions.close().await;
            unshown(&name, &warnings);
            return left.ok().transpose().map(drop);
        }
    };
    app.show_startup(warnings, unreadable);
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        TerminalGuard::restore();
        previous(info);
    }));
    let guard = TerminalGuard::enter()?;
    // The terminal is asked here: raw mode keeps its replies off the screen, nothing
    // else reads its input yet, and the clear below removes what it drew of a request
    // it does not know.
    let (colors, typed) = colors::Colors::choose()?;
    theme::install(look, colors);
    let (output, mut writer) = frames::Writer::spawn(io::stdout());
    let mut terminal = ratatui::Terminal::new(backend::Terminal::new(output, colors))?;
    // The frame buffers are empty. Clear the screen directly: Terminal::clear asks
    // for a cursor position to restore, which the terminal may never report.
    ratatui::backend::Backend::clear(terminal.backend_mut())?;
    let mut input = futures_util::stream::iter(typed.into_iter().map(Ok)).chain(EventStream::new());
    let mut ticks = tokio::time::interval(TICK);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut pacer = frames::Pacer::default();
    match initial_input {
        Some(InitialInput::Script(path)) => app.start_script(path),
        Some(InitialInput::Prompt { text, images }) => app.start_prompt(text, images).await,
        None => {}
    }
    let mut host = shell::Host::new(app, rx);
    // Why the terminal lost its server, which ends it.
    let mut ended = None;
    let result: io::Result<()> = async {
        // A menu an event opened is drawn before the next event: its rows are what
        // it pages by.
        let mut opened = false;
        // Quitting ends interaction at once; sessions stop after the terminal is back.
        while host.settle() && !host.quitting() {
            let app = host.app();
            let now = Instant::now();
            if app.dirty && !writer.busy() && pacer.due().is_none_or(|due| due <= now) {
                draw_terminal(&mut terminal, app)?;
                pacer.drawn(now, now.elapsed());
                app.dirty = false;
                opened = false;
            }
            if let Some(text) = app.clipboard.take() {
                copy_terminal(terminal.backend_mut(), &text)?;
            }
            writer.send()?;
            // A frame held back by the writer waits for it; otherwise for the budget.
            let busy = writer.busy();
            let budget = pacer.due().filter(|_| app.dirty && !busy);
            tokio::select! {
                event = input.next(), if !opened => match event {
                    Some(Ok(event)) => {
                        opened = apply(&mut host, &mut pacer, event)
                            || drain(&mut input, &mut host, &mut pacer).await?;
                    }
                    Some(Err(error)) => return Err(error),
                    None => break,
                },
                event = host.next() => host.handle(event).await,
                _ = ticks.tick() => host.tick(),
                written = writer.written(), if busy => written?,
                _ = tokio::time::sleep_until(budget.unwrap_or(now)), if budget.is_some() => {},
                _ = signals.next() => host.quit(),
                message = &mut lost, if ended.is_none() => {
                    ended = Some(message);
                    host.quit();
                }
            }
        }
        Ok(())
    }
    .await;
    // Everything drawn reaches the terminal before it is restored, and it is restored
    // before sessions stop and close, which can take a while: nothing the terminal
    // reports meanwhile is left for the shell.
    drop(terminal);
    let written = writer.join();
    drop(input);
    drop(guard);
    // Its sessions stop in order, however long that takes, on the shell's screen; a stop
    // signal meanwhile, Ctrl+C now among them, ends it at once.
    signals.then_exit(format!("{name}: asked again to stop; exiting at once"));
    let closing = async {
        if host.quitting() {
            host.wind_down().await;
        }
        host.close().await
    };
    // Losing the server while its sessions stop leaves nothing to wait for, and is
    // told as losing it at any other time is.
    let closed = match ended {
        Some(_) => closing.await,
        None => tokio::select! {
            biased;
            message = &mut lost => {
                ended = Some(message);
                Ok(())
            }
            closed = closing => closed,
        },
    };
    discard_input();
    if let Some(ended) = ended {
        return Err(ended.into());
    }
    closed?;
    result?;
    written?;
    Ok(())
}

/// Report `warnings` the configuration of `name`'s sessions gave: with no screen to show
/// them on, they precede the error that ends start-up.
fn unshown(name: &skyhook_display::identity::HostName, warnings: &[String]) {
    for warning in warnings {
        let warning = skyhook_base::label::escape_controls(warning);
        eprintln!("{name} config: {warning}");
    }
}

/// Input continuing a gesture (pointer motion, drags, wheel steps) repaints within
/// the frame budget; anything else paints as soon as the writer is free. Whether
/// the event opened a menu.
fn apply(host: &mut shell::Host, pacer: &mut frames::Pacer, event: Event) -> bool {
    use crossterm::event::MouseEventKind as Kind;
    let gesture = matches!(&event, Event::Mouse(mouse) if matches!(
        mouse.kind,
        Kind::Moved
            | Kind::Drag(_)
            | Kind::ScrollUp
            | Kind::ScrollDown
            | Kind::ScrollLeft
            | Kind::ScrollRight
    ));
    if !gesture {
        pacer.input();
    }
    let menu = |host: &mut shell::Host| host.app().menu.as_ref().map(|menu| menu.id);
    let shown = menu(host);
    host.app().event(event);
    menu(host).is_some_and(|opened| shown != Some(opened))
}

/// Apply every input event already queued, so one frame answers a burst: a window
/// drag relays out once, for its latest size. A host request is settled first, and
/// a menu an event opened is drawn first: whether one was.
async fn drain(
    input: &mut (impl Stream<Item = io::Result<Event>> + Unpin),
    host: &mut shell::Host,
    pacer: &mut frames::Pacer,
) -> io::Result<bool> {
    while host.app().host.is_none() && host.app().stage != app::Stage::Stopped {
        // Poll with this task's waker: crossterm keeps the first waker it is given
        // until input arrives, so a no-op waker would strand later input.
        let next = std::future::poll_fn(|cx| Poll::Ready(input.poll_next_unpin(cx))).await;
        match next {
            Poll::Ready(Some(Ok(event))) => {
                if apply(host, pacer, event) {
                    return Ok(true);
                }
            }
            Poll::Ready(Some(Err(error))) => return Err(error),
            Poll::Ready(None) | Poll::Pending => break,
        }
    }
    Ok(false)
}

/// Buffer each frame and present it atomically on terminals supporting synchronized output.
fn draw_terminal<W: Write>(
    terminal: &mut ratatui::Terminal<backend::Terminal<W>>,
    app: &mut App,
) -> io::Result<()> {
    queue!(terminal.backend_mut(), BeginSynchronizedUpdate)?;
    let rendered = terminal.draw(|frame| render::draw(frame, app)).map(|_| ());
    // End synchronization even if rendering fails, so the terminal is never left frozen.
    let ended = execute!(terminal.backend_mut(), EndSynchronizedUpdate);
    rendered.and(ended)
}

fn copy_terminal(output: &mut impl Write, text: &str) -> io::Result<()> {
    use base64::Engine as _;
    write!(
        output,
        "\x1b]52;c;{}\x07",
        base64::engine::general_purpose::STANDARD.encode(text)
    )
}
