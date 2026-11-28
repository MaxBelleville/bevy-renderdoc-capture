/// Resource for triggering a renderdoc capture using [RenderDocTrigger::capture].
///
/// Triggers are handled during [ExtractSchedule] and you should enable capture prior.
///


use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::{ptr::null, sync::Mutex};

use bevy::prelude::*;
use bevy::render::{ExtractSchedule, Render, RenderApp, RenderSystems};

type RenderDoc = renderdoc::RenderDoc<renderdoc::V100>;

/// Keeps `renderdoc.dll` mapped for the lifetime of the process. `renderdoc`'s
/// `V100::load()` only looks for an *already loaded* module, so loading the DLL
/// ourselves is what lets a plain `cargo run` (or the exe launched by hand)
/// use the in-app capture API without going through the RenderDoc UI.
static RENDERDOC_LIB: OnceLock<libloading::Library> = OnceLock::new();

/// Try to load RenderDoc into this process before the graphics API is created.
///
/// When the app *is* launched by RenderDoc the module is already present and
/// `RenderDoc::new()` finds it on its own; loading it again is harmless. On
/// Windows we probe the usual install locations (plus an explicit
/// `RENDERDOC_PATH` override and the exe's own folder) because RenderDoc does
/// not add its DLL directory to `PATH`.
fn ensure_renderdoc_loaded() -> bool {
    #[cfg(windows)]
    {
        if RENDERDOC_LIB.get().is_some() {
            return true;
        }
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Some(dir) = std::env::var_os("RENDERDOC_PATH") {
            let dir = PathBuf::from(dir);
            candidates.push(dir.join("renderdoc.dll"));
            candidates.push(dir);
        }
        candidates.push(PathBuf::from(r"C:\Program Files\RenderDoc\renderdoc.dll"));
        candidates.push(PathBuf::from(r"C:\Program Files (x86)\RenderDoc\renderdoc.dll"));
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                candidates.push(dir.join("renderdoc.dll"));
            }
        }
        for path in candidates {
            // SAFETY: loading a library has no Rust-side side effects; we keep
            // the handle in the static above so it is never unloaded.
            if let Ok(lib) = unsafe { libloading::Library::new(&path) } {
                let _ = RENDERDOC_LIB.set(lib);
                return true;
            }
        }
        // Last resort: let the OS search PATH.
        // SAFETY: see above.
        if let Ok(lib) = unsafe { libloading::Library::new("renderdoc.dll") } {
            let _ = RENDERDOC_LIB.set(lib);
            return true;
        }
        false
    }
    #[cfg(not(windows))]
    {
        // On Linux/Android RenderDoc is injected via a Vulkan/GL layer; there
        // is no single well-known library path to load from here.
        false
    }
}

#[derive(Resource)]
struct RenderDocData {
    capture_requested: Arc<AtomicBool>,
    is_capture_active: bool,
    api: Mutex<RenderDoc>,
}

/// The RenderDoc capture plugin.
pub struct RenderDocPlugin {
    key_code: Option<KeyCode>,
}


#[derive(Resource)]
pub struct RenderDocTrigger {
    is_capture_active: Arc<AtomicBool>,
}

impl RenderDocTrigger {
    /// Trigger capturing the next frame for RenderDoc.
    ///
    /// This operation cannot be undone.
    pub fn capture(&self) {
        self.is_capture_active.store(true, Ordering::SeqCst);
    }
}

impl Default for RenderDocPlugin {
    fn default() -> Self {
        Self {
            key_code: Some(KeyCode::F10),
        }
    }
}

impl RenderDocPlugin {
    /// Create a new RenderDocPlugin with a specific key code set as the trigger key, instead of the default F10.
    pub fn new_with_trigger_key(key_code: KeyCode) -> Self {
        Self {
            key_code: Some(key_code),
        }
    }

    /// Creates a new RenderDocPlugin with no default hook. [RenderDocTrigger] must be used manually to trigger a capture.
    pub fn new_without_trigger() -> Self {
        Self { key_code: None }
    }
}

impl Plugin for RenderDocPlugin {
    fn build(&self, app: &mut bevy::app::App) {
        let loaded_here = ensure_renderdoc_loaded();
        let renderdoc = match RenderDoc::new() {
            Ok(r) => r,
            Err(e) => {
                error!(
                    "RenderDoc could not be loaded (self-load: {}), not registering capture hook: {}",
                    loaded_here, e
                );
                return;
            }
        };

        info!(
            "RenderDoc available, registering capture hook (loaded by app: {})",
            loaded_here
        );

        let is_capture_active = Arc::new(AtomicBool::new(false));

        app.insert_resource(RenderDocTrigger {
            is_capture_active: is_capture_active.clone(),
        });

        let sub_app = app.sub_app_mut(RenderApp);

        sub_app.add_systems(ExtractSchedule, start_capture);
        sub_app.add_systems(
            Render,
            after_render_end_capture
                .after(RenderSystems::Render)
                .before(RenderSystems::Cleanup),
        );

        sub_app.insert_resource(RenderDocData {
            capture_requested: is_capture_active,
            is_capture_active: false,
            api: Mutex::new(renderdoc),
        });

        if let Some(key_code) = self.key_code {
            app.add_systems(
                PostUpdate,
                move |keys: Res<ButtonInput<KeyCode>>, trigger: Res<RenderDocTrigger>| {
                    if keys.just_pressed(key_code) {
                        trigger.capture();
                    }
                },
            );
        }
    }
}

/// Default system for starting a capture, based on a key press.
fn start_capture(mut renderdoc: ResMut<RenderDocData>) {
    if renderdoc
        .capture_requested
        .fetch_and(false, Ordering::SeqCst)
    {
        renderdoc.is_capture_active = true;
        let api = renderdoc.api.get_mut().unwrap();
        api.start_frame_capture(null(), null());
    }
}

/// Post-render disable frame capture if it was on.
fn after_render_end_capture(mut renderdoc: ResMut<RenderDocData>) {
    // Check if the capture is active, and disable it if it is.
    if !renderdoc.is_capture_active {
        return;
    }

    renderdoc.is_capture_active = false;

    let api = renderdoc.api.get_mut().unwrap();
    api.end_frame_capture(null(), null());
}
