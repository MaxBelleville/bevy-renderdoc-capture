//! In-app RenderDoc captures for Bevy.
//!
//! Call [`enable_renderdoc_early()`] as the first thing in `main()`, before
//! `App::new()`, then add [`RenderDocPlugin`] to the app. The early call is
//! required: RenderDoc must hook the graphics API before Bevy creates the
//! wgpu/Vulkan device, which happens in `RenderPlugin::build()`.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::{ptr::null, sync::Mutex};

use bevy::prelude::*;
use bevy::render::{ExtractSchedule, Render, RenderApp, RenderSystems};

type RenderDoc = renderdoc::RenderDoc<renderdoc::V100>;

/// Keeps `renderdoc.dll` (or `librenderdoc.so`) mapped for the entire process.
///
/// RenderDoc installs its graphics-API hooks when the module is loaded. Those
/// hooks must be in place *before* the wgpu/Vulkan device is created. A device
/// created beforehand is invisible to RenderDoc: the in-app API still accepts
/// `start_frame_capture`/`end_frame_capture`, but no `.rdc` file is written.
static RENDERDOC_LIB: OnceLock<libloading::Library> = OnceLock::new();

/// Load RenderDoc into this process so it can hook device creation.
///
/// **Call this as the very first thing in `main()`, before `App::new()`.**
/// In particular, calling it from a plugin's `build()` is too late with Bevy
/// 0.20: `RenderPlugin::build()` has already created the wgpu device by then.
/// The hook registers and F10 is delivered, but no capture file is produced.
///
/// The call is idempotent; once the module is mapped, later calls return
/// immediately. If the process was launched from the RenderDoc UI the module
/// is already present and loading it here again is harmless.
///
/// Returns `true` if a RenderDoc module is mapped into the process, `false` if
/// none of the known locations worked (captures then only work if RenderDoc
/// injected itself, e.g. through the UI or a Vulkan layer).
///
/// Windows locations, in order: `RENDERDOC_PATH` (either the DLL itself or its
/// directory), the two standard Program Files install paths, the executable's
/// own directory, and finally the OS `PATH` search. On non-Windows targets the
/// equivalent `librenderdoc.so` names are probed.
///
/// Callers that want to opt out (for example when launching through the
/// RenderDoc UI) should skip this call behind their own configuration, e.g. an
/// environment variable checked in `main()`.
///
/// # Example
///
/// ```no_run
/// bevy_renderdoc_capture::enable_renderdoc_early();
///
/// let mut app = bevy::app::App::new();
/// // ... add your plugins, including `RenderDocPlugin`
/// app.run();
/// ```
pub fn enable_renderdoc_early() -> bool {
    if RENDERDOC_LIB.get().is_some() {
        return true;
    }

    #[cfg(windows)]
    {
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Some(dir) = std::env::var_os("RENDERDOC_PATH") {
            let dir = PathBuf::from(dir);
            candidates.push(dir.join("renderdoc.dll"));
            candidates.push(dir);
        }
        candidates.push(PathBuf::from(r"C:\Program Files\RenderDoc\renderdoc.dll"));
        candidates.push(PathBuf::from(
            r"C:\Program Files (x86)\RenderDoc\renderdoc.dll",
        ));
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                candidates.push(dir.join("renderdoc.dll"));
            }
        }
        for path in candidates {
            // SAFETY: loading a library has no Rust-side side effects; the
            // handle is kept in the static above so it is never unloaded.
            if let Ok(lib) = unsafe { libloading::Library::new(&path) } {
                keep_mapped(lib);
                return true;
            }
        }
        // Last resort: let the OS search PATH.
        if let Ok(lib) = unsafe { libloading::Library::new("renderdoc.dll") } {
            keep_mapped(lib);
            return true;
        }
    }

    #[cfg(not(windows))]
    {
        // RenderDoc also ships `librenderdoc.so`. The UI-launched Vulkan-layer
        // route works without this, but self-loading the library enables the
        // in-app API for plain process launches too.
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Some(dir) = std::env::var_os("RENDERDOC_PATH") {
            candidates.push(PathBuf::from(dir).join("librenderdoc.so"));
        }
        candidates.push(PathBuf::from("/usr/lib/librenderdoc.so"));
        candidates.push(PathBuf::from("/usr/local/lib/librenderdoc.so"));
        for path in candidates {
            // SAFETY: see above.
            if let Ok(lib) = unsafe { libloading::Library::new(&path) } {
                keep_mapped(lib);
                return true;
            }
        }
        if let Ok(lib) = unsafe { libloading::Library::new("librenderdoc.so") } {
            keep_mapped(lib);
            return true;
        }
    }

    false
}

/// Store the handle, or drop it if another thread won the race (the module is
/// still mapped in that case).
fn keep_mapped(lib: libloading::Library) {
    if let Err(lib) = RENDERDOC_LIB.set(lib) {
        drop(lib);
    }
}

#[derive(Resource)]
struct RenderDocData {
    capture_requested: Arc<AtomicBool>,
    is_capture_active: bool,
    api: Mutex<RenderDoc>,
}

/// The RenderDoc capture plugin.
///
/// Add this after `DefaultPlugins`. The RenderDoc module itself must be
/// loaded earlier with [`enable_renderdoc_early()`], before `App::new()`.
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
        // Fallback for apps that skip the explicit early load. By this point
        // `RenderPlugin::build()` has already created the device, so warn: the
        // API will work but captures may silently produce no file.
        let was_loaded = RENDERDOC_LIB.get().is_some();
        let loaded_here = enable_renderdoc_early();
        if loaded_here && !was_loaded {
            warn!(
                "RenderDoc was loaded from `RenderDocPlugin::build()`, which is too late to hook \
                 wgpu/Vulkan device creation in Bevy 0.20. Captures may register but produce no \
                 file. Call `enable_renderdoc_early()` at the start of `main()`, before `App::new()`."
            );
        }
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
