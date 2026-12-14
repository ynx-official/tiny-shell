#![windows_subsystem = "windows"]

use app::assets::Assets;
use gpui::KeyBinding;

mod ai;
mod app;
mod backend;
mod crypto;
mod docker;
mod feedback;
mod managed_key_dialogs;
mod modal_dialog;
mod session;
mod sftp;
mod sync;
mod system;
mod terminal;

rust_i18n::i18n!("locales", fallback = "en");

gpui::actions!(tiny_shell_terminal, [TerminalTabKey, TerminalBacktabKey]);

pub(crate) use app::keybinding_recorder::{
    ClosePane, Copy, DetachTabToWindow, FocusPaneDown, FocusPaneLeft, FocusPaneRight, FocusPaneUp,
    MoveTabNextWindow, MoveTabPreviousWindow, NewSsh, NewWindow, OpenSearch, OpenSession,
    OpenSettings, OpenTransfers, Paste, SplitPaneDown, SplitPaneLeft, SplitPaneRight, SplitPaneUp,
    ToggleSftpZoom, ToggleSidebar,
};

pub(crate) use app::{PaneLayout, SelectorEntry, SftpContextMenuState, TabGroup, TinyShell};

fn main() {
    let command = std::env::args_os().nth(1);
    let is_proxy_helper = command.as_deref() == Some(std::ffi::OsStr::new("--ssh-proxy-tun"))
        || (cfg!(target_os = "macos")
            && command.as_deref() == Some(std::ffi::OsStr::new("--ssh-proxy-system")));
    if is_proxy_helper {
        std::process::exit(backend::proxy_access::helper_main());
    }
    #[cfg(debug_assertions)]
    if std::env::args().nth(1).as_deref() == Some("--audit-preview") {
        app::audit::preview::run();
        return;
    }
    if std::env::args().nth(1).as_deref() == Some("--mcp") {
        if tiny_shell_mcp::stdio::run(std::env::args().skip(2)).is_err() {
            eprintln!(
                "MCP bridge could not start; check the client registration and configuration."
            );
            std::process::exit(1);
        }
        std::process::exit(0);
    }
    app::startup::sync_macos_launch_environment();
    app::startup::init_logging();

    #[cfg(target_os = "macos")]
    let app = gpui_platform::application()
        .with_assets(Assets)
        .with_quit_mode(gpui::QuitMode::LastWindowClosed);

    #[cfg(not(target_os = "macos"))]
    let app = gpui_platform::application()
        .with_assets(Assets)
        .with_quit_mode(gpui::QuitMode::LastWindowClosed);

    // Reopen reuses the active window repository when possible. When the last
    // window was closed, the registry is empty and a fresh repository is needed.
    app.on_reopen(|cx| {
        let config_repository = app::config_repository_for_open_window(cx)
            .unwrap_or_else(app::config_persistence::ConfigRepository::new);
        app::startup::open_new_window(None, None, config_repository, cx);
    });
    app.run(move |cx| {
        gpui_component::init(cx);
        cx.bind_keys([
            KeyBinding::new(
                "tab",
                TerminalTabKey,
                Some(app::constants::TERMINAL_KEY_CONTEXT),
            ),
            KeyBinding::new(
                "shift-tab",
                TerminalBacktabKey,
                Some(app::constants::TERMINAL_KEY_CONTEXT),
            ),
        ]);
        app::startup::bind_workspace_keys(cx);
        app::theme::load_embedded_themes(cx);
        app::startup::open_main_window(cx);
    });
}
