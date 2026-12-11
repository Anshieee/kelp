//! Kelp desktop shell: main window, frameless pet, and the summonable panel.
//!
//! The pet is the avatar: it lives at the bottom right of the primary monitor
//! and carries no window chrome. The panel opens to its **left**, bottom edges
//! aligned, so growing it upward never pushes it off screen. Clicking the pet
//! or the global shortcut runs the same toggle.
//!
//! No chat logic lives here. Unsigned dev builds only: no updater keys, no
//! signing step. No telemetry.

#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod account_session;
// The reviewed `local_qualification::account_launch` adapter reaches the
// descriptor-relative account storage half, so the feature-gated qualification
// build must declare it. The test build keeps its existing declaration.
#[cfg(all(
    any(
        test,
        all(feature = "local-qualification", feature = "bundled-runtime")
    ),
    target_os = "linux",
    target_arch = "x86_64"
))]
mod account_storage;
mod bridge;
#[cfg(all(
    any(test, feature = "bundled-runtime"),
    target_os = "linux",
    target_arch = "x86_64"
))]
mod bundled_runtime;
#[cfg(all(
    any(test, feature = "bundled-runtime"),
    target_os = "linux",
    target_arch = "x86_64"
))]
mod local_admission;
#[cfg(all(
    feature = "local-qualification",
    feature = "bundled-runtime",
    target_os = "linux",
    target_arch = "x86_64"
))]
mod local_qualification;
mod local_runtime;
#[cfg(all(
    any(test, feature = "local-dev", feature = "bundled-runtime"),
    target_os = "linux"
))]
mod local_supervisor;
#[cfg(all(
    any(test, feature = "local-dev", feature = "bundled-runtime"),
    target_os = "linux"
))]
mod local_transport;
// Write-only provider credential store. Declared for every build so the crate
// surface stays uniform. The three commands are registered only on the hosted
// and explicit `local-dev` paths below; the bundled setup shell also manages
// the state (see `setup_desktop::run`) for Rust-owned user-key admission, but
// registers no provider-key IPC.
mod provider_key;
#[cfg(all(
    any(test, feature = "bundled-runtime"),
    target_os = "linux",
    target_arch = "x86_64"
))]
mod setup_desktop;
#[cfg(all(
    any(test, feature = "bundled-runtime"),
    target_os = "linux",
    target_arch = "x86_64"
))]
mod setup_flow;
#[cfg(all(
    any(test, feature = "bundled-runtime"),
    target_os = "linux",
    target_arch = "x86_64"
))]
mod setup_state;

use local_runtime::DesktopBackend;
#[cfg(all(feature = "local-dev", target_os = "linux"))]
use local_runtime::{LocalConfig, LocalSession};

use tauri::{Emitter, LogicalSize, Manager, PhysicalPosition, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};

#[cfg(not(all(
    feature = "bundled-runtime",
    target_os = "linux",
    target_arch = "x86_64"
)))]
use mouse_position::mouse_position::Mouse;
#[cfg(not(all(
    feature = "bundled-runtime",
    target_os = "linux",
    target_arch = "x86_64"
)))]
use serde::Serialize;

/// Where the eyes should look, normalised to -1..1 relative to the orb.
#[cfg(not(all(
    feature = "bundled-runtime",
    target_os = "linux",
    target_arch = "x86_64"
)))]
#[derive(Clone, Serialize)]
struct Gaze {
    x: f32,
    y: f32,
}

const OVERLAY_SHORTCUT: &str = "CommandOrControl+Shift+Space";
/// Panel width in logical pixels. The webview keeps this width in both states.
const PANEL_WIDTH: f64 = 400.0;
/// Compact bar height in logical pixels. Expanded height is driven from JS.
const PANEL_COMPACT_HEIGHT: f64 = 76.0;
/// Pet window side in logical pixels: a small floating orb, not a panel.
const PET_SIZE: f64 = 96.0;

/// Park the panel to the left of the orb with the bottom edges aligned, inside
/// the pet's monitor. Falls back to the right side only when the left is out of
/// room (a pet parked against the left edge).
fn place_beside_pet(
    app: &tauri::AppHandle,
    window: &tauri::WebviewWindow,
    width: f64,
    height: f64,
) {
    let Some(pet) = app.get_webview_window("pet") else {
        return;
    };
    let (Ok(pet_pos), Ok(pet_size), Ok(scale)) = (
        pet.outer_position(),
        pet.outer_size(),
        window.scale_factor(),
    ) else {
        return;
    };

    let panel_w = (width * scale).round() as i32;
    let panel_h = (height * scale).round() as i32;
    let gap = (12.0 * scale).round() as i32;

    let (min_x, min_y, max_x, max_y) = pet
        .current_monitor()
        .ok()
        .flatten()
        .map(|monitor| {
            let origin = monitor.position();
            let size = monitor.size();
            (
                origin.x,
                origin.y,
                origin.x + size.width as i32,
                origin.y + size.height as i32,
            )
        })
        .unwrap_or((0, 0, i32::MAX, i32::MAX));

    // Default: to the left of the orb.
    let mut x = pet_pos.x - panel_w - gap;
    if x < min_x + 8 {
        x = pet_pos.x + pet_size.width as i32 + gap;
    }
    if x + panel_w > max_x - 8 {
        x = max_x - panel_w - 8;
    }
    if x < min_x + 8 {
        x = min_x + 8;
    }

    // Bottom edges aligned: the panel grows upward as it expands.
    let mut y = pet_pos.y + pet_size.height as i32 - panel_h;
    if y < min_y + 8 {
        y = min_y + 8;
    }
    if y + panel_h > max_y - 8 {
        y = max_y - panel_h - 8;
    }

    let _ = window.set_position(PhysicalPosition::new(x, y));
}

/// Summon the panel: reset to the compact bar, park it beside the orb, focus it.
fn show_panel(app: &tauri::AppHandle) {
    let Some(window) = app.get_webview_window("overlay") else {
        return;
    };
    let _ = window.set_size(LogicalSize::new(PANEL_WIDTH, PANEL_COMPACT_HEIGHT));
    place_beside_pet(app, &window, PANEL_WIDTH, PANEL_COMPACT_HEIGHT);
    let _ = window.show();
    let _ = window.set_focus();
}

/// The one toggle: pet click and global shortcut both land here.
fn toggle_panel(app: &tauri::AppHandle) {
    let Some(window) = app.get_webview_window("overlay") else {
        return;
    };
    if window.is_visible().unwrap_or(false) {
        let _ = window.hide();
    } else {
        show_panel(app);
    }
}

/// Exposed to the pet window so a tap on the orb summons or dismisses the panel.
#[tauri::command]
fn toggle_overlay(app: tauri::AppHandle) {
    toggle_panel(&app);
}

/// Resize and immediately re-park, so expanding keeps the bottom edge stable
/// instead of growing down past the screen.
#[tauri::command]
fn resize_overlay(app: tauri::AppHandle, width: f64, height: f64) {
    let Some(window) = app.get_webview_window("overlay") else {
        return;
    };
    let _ = window.set_size(LogicalSize::new(width, height));
    place_beside_pet(&app, &window, width, height);
}

/// Bring the full app forward. Rebuilds the window if it was ever destroyed, so
/// "Open full app" can never silently do nothing.
#[tauri::command]
fn open_main(app: tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
        return;
    }
    let _ = WebviewWindowBuilder::new(&app, "main", WebviewUrl::App("index.html".into()))
        .title("Kelp")
        .inner_size(1120.0, 760.0)
        .min_inner_size(880.0, 600.0)
        .build();
}

/// Open one validated http(s) link in the system browser. The webview never
/// navigates itself: markdown links call this command instead of following href.
#[tauri::command]
fn open_external(url: String) -> Result<(), String> {
    let link = url.trim();
    if link.len() > 2048
        || !(link.starts_with("http://") || link.starts_with("https://"))
        || link.bytes().any(|byte| byte.is_ascii_control() || byte == b' ')
    {
        return Err("unsupported link".into());
    }
    #[cfg(target_os = "linux")]
    let child = std::process::Command::new("xdg-open").arg(link).spawn();
    #[cfg(target_os = "macos")]
    let child = std::process::Command::new("open").arg(link).spawn();
    #[cfg(target_os = "windows")]
    let child = std::process::Command::new("cmd")
        .args(["/C", "start", "", link])
        .spawn();
    child
        .map(|_| ())
        .map_err(|_| "could not open link".to_string())
}

/// Debug scaffold: ask the main window to fabricate an inline computer card.
///
/// The webview gates this behind `import.meta.env.DEV`, so a release build
/// never listens; the command exists so the card can also be fired from
/// devtools or a script while the backend has no `surface: "computer"` event
/// to emit yet.
#[tauri::command]
fn debug_computer_card(app: tauri::AppHandle) {
    let _ = app.emit_to("main", "debug-computer-card", ());
}

/// Hide the panel when focus leaves it — unless the orb or the main window took
/// focus. Those two are part of the app, and the orb runs its own toggle; hiding
/// here first would make that toggle re-show the panel instead of closing it.
fn watch_overlay_blur(app: &tauri::AppHandle) {
    let Some(overlay) = app.get_webview_window("overlay") else {
        return;
    };
    let handle = app.clone();
    overlay.on_window_event(move |event| {
        if !matches!(event, tauri::WindowEvent::Focused(false)) {
            return;
        }
        let app = handle.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(140));
            let ours = ["pet", "main"].iter().any(|label| {
                app.get_webview_window(label)
                    .and_then(|w| w.is_focused().ok())
                    .unwrap_or(false)
            });
            if ours {
                return;
            }
            if let Some(window) = app.get_webview_window("overlay") {
                let _ = window.hide();
            }
        });
    });
}

/// Park the orb at the bottom right of the primary monitor.
fn place_pet(app: &tauri::AppHandle) {
    let Some(pet) = app.get_webview_window("pet") else {
        return;
    };
    let Ok(Some(monitor)) = pet.primary_monitor() else {
        return;
    };
    // Pin the size too: some platforms pad a frameless window past the
    // configured width, leaving an invisible strip beside the orb.
    let _ = pet.set_size(LogicalSize::new(PET_SIZE, PET_SIZE));
    let scale = monitor.scale_factor();
    let origin = monitor.position();
    let size = monitor.size();
    let pet_px = (PET_SIZE * scale).round() as i32;
    let margin_x = (24.0 * scale).round() as i32;
    let margin_y = (96.0 * scale).round() as i32;
    let x = origin.x + size.width as i32 - pet_px - margin_x;
    let y = origin.y + size.height as i32 - pet_px - margin_y;
    let _ = pet.set_position(PhysicalPosition::new(x, y));
}

/// Closing the main window hides it instead of destroying it: the orb and the
/// panel stay live, and "Open full app" is always a show, never a rebuild.
fn keep_main_alive(app: &tauri::AppHandle) {
    let Some(main) = app.get_webview_window("main") else {
        return;
    };
    let window = main.clone();
    main.on_window_event(move |event| {
        if let tauri::WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();
            let _ = window.hide();
        }
    });
}

/// Local has no orb-only lifetime, so an ordinary main-window close is a
/// request to exit the whole app. Tauri then emits `RunEvent::Exit`, whose
/// existing handler owns the single closed-flag/drain/reap teardown.
fn close_local_on_main_exit(app: &tauri::AppHandle) {
    let Some(main) = app.get_webview_window("main") else {
        return;
    };
    let handle = app.clone();
    main.on_window_event(move |event| {
        if matches!(event, tauri::WindowEvent::CloseRequested { .. }) {
            handle.exit(0);
        }
    });
}

/// Feed the orb the cursor position from anywhere on screen. A webview only
/// sees pointer events inside its own window, so without this the eyes freeze
/// the moment the cursor leaves the 96px orb.
#[cfg(not(all(
    feature = "bundled-runtime",
    target_os = "linux",
    target_arch = "x86_64"
)))]
fn spawn_gaze_emitter(app: tauri::AppHandle) {
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_millis(60));

        let Some(pet) = app.get_webview_window("pet") else {
            continue;
        };
        if !pet.is_visible().unwrap_or(false) {
            continue;
        }
        let (Ok(position), Ok(size)) = (pet.outer_position(), pet.outer_size()) else {
            continue;
        };
        let Mouse::Position { x, y } = Mouse::get_mouse_position() else {
            continue;
        };

        let half_w = size.width as f32 / 2.0;
        let half_h = size.height as f32 / 2.0;
        let centre_x = position.x as f32 + half_w;
        let centre_y = position.y as f32 + half_h;

        // Normalise per direction against the screen edge, so the eyes reach
        // full deflection exactly at the edge of the monitor. A fixed radius
        // would leave a bottom-right orb unable to look right or down.
        let (left, top, right, bottom) = pet
            .current_monitor()
            .ok()
            .flatten()
            .map(|monitor| {
                let origin = monitor.position();
                let monitor_size = monitor.size();
                (
                    origin.x as f32,
                    origin.y as f32,
                    (origin.x + monitor_size.width as i32) as f32,
                    (origin.y + monitor_size.height as i32) as f32,
                )
            })
            .unwrap_or((
                centre_x - half_w * 3.0,
                centre_y - half_h * 3.0,
                centre_x + half_w * 3.0,
                centre_y + half_h * 3.0,
            ));

        let span_x = if (x as f32) < centre_x {
            centre_x - left
        } else {
            right - centre_x
        };
        let span_y = if (y as f32) < centre_y {
            centre_y - top
        } else {
            bottom - centre_y
        };

        let nx = ((x as f32 - centre_x) / span_x.max(1.0)).clamp(-1.0, 1.0);
        let ny = ((y as f32 - centre_y) / span_y.max(1.0)).clamp(-1.0, 1.0);

        let _ = pet.emit("pet-gaze", Gaze { x: nx, y: ny });
    });
}

/// A frameless transparent window still has a webview paint color. Clear it so
/// the pet and overlay show their own transparent pages instead of a white
/// rectangle on compositors that otherwise honor window transparency.
fn clear_webview_background(app: &tauri::AppHandle) {
    for label in ["pet", "overlay"] {
        if let Some(window) = app.get_webview_window(label) {
            let _ = window.set_background_color(Some(tauri::webview::Color(0, 0, 0, 0)));
        }
    }
}

/// Window, shortcut, and focus effects shared by both backends. The Local
/// path deliberately omits the live pointer poll, which is a hosted-only
/// desk-pet effect.
pub(crate) fn install_window_effects(
    app: &tauri::AppHandle,
    backend: DesktopBackend,
) -> Result<(), Box<dyn std::error::Error>> {
    app.global_shortcut().register(OVERLAY_SHORTCUT)?;
    place_pet(app);
    clear_webview_background(app);
    watch_overlay_blur(app);
    // Hosted keeps close-to-hide; Local turns an ordinary main close into an
    // orderly app exit so `RunEvent::Exit` can reap the sidecar.
    match backend {
        DesktopBackend::Hosted => keep_main_alive(app),
        DesktopBackend::Local => close_local_on_main_exit(app),
    }

    // Desk pet rides on all workspaces (macOS). Elsewhere the always-on-top
    // frameless window is the whole story.
    #[cfg(target_os = "macos")]
    if let Some(pet) = app.get_webview_window("pet") {
        let _ = pet.set_visible_on_all_workspaces(true);
    }
    Ok(())
}

pub(crate) fn backend_plugin() -> tauri::plugin::TauriPlugin<tauri::Wry> {
    tauri_plugin_global_shortcut::Builder::new()
        .with_handler(|app, _shortcut, event| {
            if event.state() != ShortcutState::Pressed {
                return;
            }
            // Bundled Linux registers the shortcut while the app windows are
            // still hidden. Do not let a press map the dormant panel before
            // the surface and its effects were published. Default and
            // explicit `local-dev` builds keep the original handler.
            #[cfg(all(
                feature = "bundled-runtime",
                target_os = "linux",
                target_arch = "x86_64"
            ))]
            if !setup_desktop::view_surface_ready(app) {
                return;
            }
            toggle_panel(app);
        })
        .build()
}

/// Bundled Linux: the headless check keeps its old fixed messages/status;
/// ordinary startup is the dedicated setup/recovery shell. This build never
/// consults `KELP_DESKTOP_BACKEND` or the Local environment.
#[cfg(all(
    feature = "bundled-runtime",
    target_os = "linux",
    target_arch = "x86_64"
))]
fn main() {
    if setup_desktop::handle_check_flag() {
        return;
    }
    setup_desktop::run();
}

/// Default hosted build and the explicit `local-dev` build: unchanged backend
/// selection, IPC surface, and pet close behaviour.
#[cfg(not(all(
    feature = "bundled-runtime",
    target_os = "linux",
    target_arch = "x86_64"
)))]
fn main() {
    let backend = match local_runtime::select_backend() {
        Ok(backend) => backend,
        Err(error) => fail_startup(error),
    };

    match backend {
        DesktopBackend::Hosted => run_hosted(),
        #[cfg(all(feature = "local-dev", target_os = "linux"))]
        DesktopBackend::Local => run_local(),
        #[cfg(not(all(feature = "local-dev", target_os = "linux")))]
        DesktopBackend::Local => fail_startup(local_runtime::RuntimeError::LocalUnsupported),
    }
}

/// Shared Local teardown order for both the explicit `local-dev` path and the
/// bundled setup shell: mark closed first, drain/cancel bridge registrations,
/// then close and reap the owned child.
#[cfg(all(
    any(feature = "local-dev", feature = "bundled-runtime"),
    target_os = "linux"
))]
pub(crate) fn drain_local(handle: &tauri::AppHandle) {
    if let Some(runtime) = handle.try_state::<local_runtime::LocalRuntime>() {
        runtime.mark_closed();
    }
    if let Some(bridge) = handle.try_state::<bridge::Bridge>() {
        bridge.cancel_all_streams();
    }
    if let Some(runtime) = handle.try_state::<local_runtime::LocalRuntime>() {
        runtime.shutdown();
    }
}

/// One fixed startup failure. It runs before Tauri setup and before any
/// hosted client or fallback can be constructed.
#[cfg(not(all(
    feature = "bundled-runtime",
    target_os = "linux",
    target_arch = "x86_64"
)))]
fn fail_startup(error: local_runtime::RuntimeError) -> ! {
    eprintln!("kelp desktop: {error}");
    std::process::exit(2);
}

/// The default hosted path, preserved from the first bridge.
#[cfg(not(all(
    feature = "bundled-runtime",
    target_os = "linux",
    target_arch = "x86_64"
)))]
fn run_hosted() {
    tauri::Builder::default()
        .manage(bridge::Bridge::new())
        .plugin(backend_plugin())
        .invoke_handler(tauri::generate_handler![
            toggle_overlay,
            resize_overlay,
            open_main,
            open_external,
            debug_computer_card,
            bridge::bridge_server_url,
            bridge::bridge_server_status,
            bridge::bridge_backend,
            bridge::bridge_hosted_session_generation,
            bridge::bridge_sign_in,
            bridge::bridge_sign_out,
            bridge::bridge_api,
            bridge::bridge_open_stream,
            bridge::bridge_close_stream,
            provider_key::provider_key_status,
            provider_key::provider_key_save,
            provider_key::provider_key_forget
        ])
        .setup(|app| {
            let provider_keys = provider_key::ProviderKeys::for_app(app.handle())?;
            app.manage(provider_keys);
            install_window_effects(app.handle(), DesktopBackend::Hosted)?;
            spawn_gaze_emitter(app.handle().clone());
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("failed to run kelp desktop");
}

/// The explicit Local path. The supervisor and guard must succeed before the
/// builder is created; on failure nothing Tauri-owned exists yet.
#[cfg(all(feature = "local-dev", target_os = "linux"))]
fn run_local() {
    let config = match LocalConfig::from_env() {
        Ok(config) => config,
        Err(error) => fail_startup(error),
    };
    let session = match LocalSession::start(&config) {
        Ok(session) => session,
        Err(error) => fail_startup(error),
    };
    let LocalSession { runtime, transport } = session;
    let bridge = bridge::Bridge::local(transport, runtime.closed_flag());

    let app = match tauri::Builder::default()
        .manage(bridge)
        .manage(runtime)
        .plugin(backend_plugin())
        .invoke_handler(tauri::generate_handler![
            toggle_overlay,
            resize_overlay,
            open_main,
            open_external,
            debug_computer_card,
            bridge::bridge_server_url,
            bridge::bridge_server_status,
            bridge::bridge_backend,
            bridge::bridge_hosted_session_generation,
            bridge::bridge_sign_in,
            bridge::bridge_sign_out,
            bridge::bridge_api,
            bridge::bridge_open_stream,
            bridge::bridge_close_stream,
            provider_key::provider_key_status,
            provider_key::provider_key_save,
            provider_key::provider_key_forget
        ])
        .setup(|app| {
            let provider_keys = provider_key::ProviderKeys::for_app(app.handle())?;
            app.manage(provider_keys);
            install_window_effects(app.handle(), DesktopBackend::Local)?;
            // Local is a headless fixture: do not poll the live pointer.
            Ok(())
        })
        .build(tauri::generate_context!())
    {
        Ok(app) => app,
        Err(error) => {
            eprintln!("kelp desktop: failed to run: {error}");
            std::process::exit(1);
        }
    };

    app.run(|handle, event| {
        if !matches!(event, tauri::RunEvent::Exit) {
            return;
        }
        // Idempotent: mark closed first, then drain/cancel local streams, then
        // close and reap the child. LocalRuntime::Drop repeats the teardown if
        // the event never fires.
        drain_local(handle);
    });
}
