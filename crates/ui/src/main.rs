#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
// The Vulkan WSI glue is FFI: one unsafe block per call site with one SAFETY
// comment covers the few calls it makes. API names are names, not code.
#![allow(
    clippy::multiple_unsafe_ops_per_block,
    clippy::doc_markdown,
    clippy::borrow_as_ptr,
    clippy::ptr_as_ptr,
    clippy::ptr_cast_constness,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::cast_ptr_alignment,
    clippy::unnecessary_cast
)]

//! Siphon UI: a ZGUI window fed by the daemon RPC.
//!
//! Both platforms compose the interface into a wgpu texture and let libplacebo
//! draw it into the frame a chain acquired: a D3D12 flip chain imported into
//! Vulkan on Windows, a `VkSwapchainKHR` on ZGUI's Wayland surface on Linux.
//! Nothing above the renderer knows which chain is linked.

mod app;
mod atlas_copy;
mod chain;
mod chat_rooms;
mod css;
mod decode;
mod emote;
mod format;
mod gpu;
#[cfg(windows)]
mod heap_census;
mod highlights;
#[cfg(windows)]
mod interop;
mod media;
mod memory_log;
mod notify;
mod part;
mod pictures;
mod placebo;
mod presets;
mod refresh;
mod renderer;
mod riffle;
mod service;
mod settings;
mod shared;

#[cfg(windows)]
mod tray;
mod user_card;
mod window_renderer;

#[global_allocator]
static GLOBAL: memory_log::Counted = memory_log::Counted;

fn main() {
    use crate::riffle::EVENT_QUEUE_CAP;
    use crate::riffle::intent_channel;
    use crate::riffle::run;

    siphon_shared::logging::init(&siphon_shared::riffle::state_dir(service::APP_ID).join("ui.log"));

    // A scriptable process-level restart, used by tests.
    if std::env::args().any(|argument| argument == "--restart-service") {
        service::restart();
        std::process::exit(0);
    }

    // Linux has no tray, no single-instance hand-over and no toasts.
    #[cfg(windows)]
    let (tray, primary) = {
        use crate::service::APP_ID;

        notify::register_aumid();

        // A second launch wakes the first instance and exits immediately.
        if app_single_instance::notify_if_running(APP_ID) {
            return;
        }

        // The tray first, so a second launch arriving from here on has something
        // to post its show request to.
        let tray = match tray::build() {
            Ok(tray) => Some(tray),
            Err(error) => {
                tracing::error!(target: "tray", "tray build failed: {error:?}");
                None
            }
        };
        // The primary handle must outlive the app; a second launch asks the
        // window to show itself, on the GUI thread that owns it.
        (tray, app_single_instance::start_primary(APP_ID, tray::show))
    };

    #[cfg(windows)]
    memory_log::start();

    // The UI owns the daemon: it starts one that is not listening, and stops it
    // below.
    service::ensure_running();

    // Toasts are raised off the window thread, which a tray-hidden window
    // stops pumping: the RPC worker clones transitions to this thread instead.
    #[cfg(windows)]
    let notify = notify::spawn_worker();
    #[cfg(not(windows))]
    let notify = None;

    let (intents, intent_rx, wake) = intent_channel();
    let (event_tx, event_rx) = kanal::bounded(EVENT_QUEUE_CAP);
    std::thread::Builder::new()
        .name("rpc worker".to_owned())
        .spawn(move || {
            compio::runtime::Runtime::new()
                .expect("compio runtime")
                .block_on(run(intent_rx, wake, event_tx, notify));
        })
        .expect("rpc thread");

    match app::run(event_rx, intents) {
        // The daemon goes down with the window. The close button and the tray's
        // Quit stopped it already; the window manager's close did not.
        Ok(()) => {
            service::stop();
        }
        // A window that never opened leaves a daemon that may be recording.
        Err(error) => tracing::error!(target: "app", "{error:?}"),
    }
    #[cfg(windows)]
    tray::drop_action_handler();
    decode::join_closed();
    #[cfg(windows)]
    {
        drop(tray);
        drop(primary);
    }
}
