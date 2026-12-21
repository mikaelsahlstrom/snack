#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use iced::{ Application, Program, Theme };

mod app;
mod notifications;
mod message;
mod room;
mod storage;
mod subscription;
mod ui;
mod update;
mod view;
mod xmpp;

pub use app::{
    AppState, NickCompleteState, Selection, Snack,
    ACCOUNT_JID_INPUT_ID, ACCOUNT_PASSWORD_INPUT_ID, JOIN_INPUT_ID,
    MESSAGE_INPUT_ID, MESSAGE_SCROLL_ID,
};
pub use message::Message;

fn main() -> iced::Result
{
    init_logging();
    return application().run();
}

// Give the running process a real dock icon. macOS takes the dock/app icon from
// an .app bundle's .icns, not from the windowing layer's per-window icon (which
// it ignores), so a binary launched straight from the terminal would otherwise
// show a generic icon. Setting NSApplication's icon image fixes that — but it
// only sticks once the app has finished launching, so it's invoked from a short
// delayed message after startup (see Snack::new / Message::SetDockIcon), not
// before run().
#[cfg(target_os = "macos")]
pub(crate) fn set_macos_dock_icon()
{
    use objc2::ClassType;
    use objc2_app_kit::{ NSApplication, NSApplicationActivationPolicy, NSImage };
    use objc2_foundation::{ MainThreadMarker, NSData };

    let Some(mtm) = MainThreadMarker::new() else { return; };
    let app = NSApplication::sharedApplication(mtm);

    // A binary launched straight from the terminal is not a bundled .app, so it
    // can end up without regular-app status — which drops it out of the Cmd-Tab
    // switcher (and a Dock restart can surface this). Pin it to Regular so it is
    // always a focusable, switchable app.
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);

    let data = NSData::with_bytes(include_bytes!("../icon/snack-transparent-256.png"));
    let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) else { return; };
    unsafe { app.setApplicationIconImage(Some(&image)); }
}

/// Default to `debug` for snack + libxmpp when built without
/// optimisations (i.e. `cargo run`). `RUST_LOG`, when set, always wins.
fn init_logging()
{
    let default_filter = if cfg!(debug_assertions)
    {
        "snack=debug,xmpp=debug,info"
    }
    else
    {
        "info"
    };

    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or(default_filter),
    )
    .format_timestamp_millis()
    .init();
}

/// Iced's stock tokio executor starts one worker thread per CPU core. The UI's
/// async work (timers, a channel relay, short storage tasks) needs far less,
/// and every extra parked worker is another thread the scheduler may wake to
/// steal work on each event.
struct Executor(tokio::runtime::Runtime);

impl iced::Executor for Executor
{
    fn new() -> Result<Self, std::io::Error>
    {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("snack-ui-rt")
            .enable_all()
            .build()
            .map(Self)
    }

    fn spawn(&self, future: impl Future<Output = ()> + Send + 'static)
    {
        drop(self.0.spawn(future));
    }

    fn enter<R>(&self, f: impl FnOnce() -> R) -> R
    {
        let _guard = self.0.enter();
        f()
    }

    fn block_on<T>(&self, future: impl Future<Output = T>) -> T
    {
        self.0.block_on(future)
    }
}

fn application() -> Application<impl Program<Message = Message, Theme = Theme>>
{
    return iced::application(Snack::new, Snack::update, Snack::view)
                .subscription(Snack::subscription)
                .executor::<Executor>()
                .title(Snack::title)
                .theme(Snack::theme);
}
