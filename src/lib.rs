//! In-app RenderDoc captures for Bevy.
//!
//! Call [`enable_renderdoc_early()`] as the first thing in `main()`, before
//! `App::new()`, then add [`RenderDocPlugin`] to the app. The early call is
//! required: RenderDoc must hook the graphics API before Bevy creates the
//! wgpu/Vulkan device, which happens in `RenderPlugin::build()`.
//!
//! [`RenderDocTrigger::capture`] grabs one frame. Use
//! [`RenderDocTrigger::capture_frames`] to grab several consecutive frames, or
//! enable the `consecutive_keybind` feature for an automatic F9 keybind.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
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

/// Where capture `.rdc` files are written.
///
/// RenderDoc appends `_frame<number>.rdc` to the chosen path template. The
/// default is [`CapturePath::ExeDir`], so a `cargo run` puts captures next to
/// the binary (e.g. `target/debug/my_game_frame42.rdc`) instead of in
/// `%TEMP%\RenderDoc\`.
#[derive(Clone, Debug)]
pub enum CapturePath {
    /// Write next to the running executable (e.g. `target/debug/`). Default.
    ExeDir,
    /// Write to the crate root: the nearest ancestor of the executable that
    /// contains a `Cargo.toml`. Falls back to the current working directory.
    ManifestDir,
    /// Write to an explicit directory. Relative paths are resolved against the
    /// process' current working directory.
    Custom(PathBuf),
    /// Leave RenderDoc's own default in place (the system temp directory).
    RenderDocDefault,
}

impl Default for CapturePath {
    fn default() -> Self {
        Self::ExeDir
    }
}

/// Resolve [`CapturePath`] into a directory, or `None` to keep RenderDoc's
/// default.
fn resolve_capture_dir(setting: &CapturePath) -> Option<PathBuf> {
    match setting {
        CapturePath::RenderDocDefault => None,
        CapturePath::Custom(path) => Some(path.clone()),
        CapturePath::ExeDir => Some(
            std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(Path::to_path_buf))
                .or_else(|| std::env::current_dir().ok())?,
        ),
        CapturePath::ManifestDir => {
            let mut dir = std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(Path::to_path_buf))
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
            loop {
                if dir.join("Cargo.toml").is_file() {
                    return Some(dir);
                }
                if !dir.pop() {
                    break;
                }
            }
            std::env::current_dir().ok()
        }
    }
}

/// The filename part of the path template. RenderDoc's own default uses the
/// executable's name, which we mirror here.
fn capture_template_stem() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.file_stem().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("capture"))
}

#[derive(Resource)]
struct RenderDocData {
    frames_requested: Arc<AtomicU32>,
    /// Frames left in the current consecutive-capture batch.
    frames_remaining: u32,
    is_capture_active: bool,
    api: Mutex<RenderDoc>,
}

/// The RenderDoc capture plugin.
///
/// Add this after `DefaultPlugins`. The RenderDoc module itself must be
/// loaded earlier with [`enable_renderdoc_early()`], before `App::new()`.
pub struct RenderDocPlugin {
    key_code: Option<KeyCode>,
    capture_path: CapturePath,
    #[cfg(feature = "consecutive_keybind")]
    consecutive_frames: u32,
}


/// Resource for triggering RenderDoc captures with [`RenderDocTrigger::capture`]
/// or [`RenderDocTrigger::capture_frames`].
#[derive(Resource)]
pub struct RenderDocTrigger {
    frames_requested: Arc<AtomicU32>,
}

impl RenderDocTrigger {
    /// Trigger capturing the next frame for RenderDoc.
    ///
    /// This operation cannot be undone.
    pub fn capture(&self) {
        self.capture_frames(1);
    }

    /// Capture the next `count` consecutive frames, one `.rdc` file per frame.
    ///
    /// Calls made while a batch is in flight add to the remaining frames.
    /// `count == 0` is treated as `1`. This operation cannot be undone.
    pub fn capture_frames(&self, count: u32) {
        let count = count.max(1);
        self.frames_requested
            .fetch_add(count, Ordering::SeqCst);
    }
}

impl Default for RenderDocPlugin {
    fn default() -> Self {
        Self {
            key_code: Some(KeyCode::F10),
            capture_path: CapturePath::default(),
            #[cfg(feature = "consecutive_keybind")]
            consecutive_frames: 3,
        }
    }
}

impl RenderDocPlugin {
    /// Create a new RenderDocPlugin with a specific key code set as the trigger key, instead of the default F10.
    pub fn new_with_trigger_key(key_code: KeyCode) -> Self {
        Self {
            key_code: Some(key_code),
            ..Self::default()
        }
    }

    /// Creates a new RenderDocPlugin with no default hook. [RenderDocTrigger] must be used manually to trigger a capture.
    pub fn new_without_trigger() -> Self {
        Self {
            key_code: None,
            ..Self::default()
        }
    }

    /// Set where capture `.rdc` files are saved. Defaults to
    /// [`CapturePath::ExeDir`] (next to the executable, e.g. `target/debug/`).
    ///
    /// ```no_run
    /// # use bevy::prelude::*;
    /// # use bevy_renderdoc_capture::{CapturePath, RenderDocPlugin};
    /// let plugin = RenderDocPlugin::default()
    ///     .with_capture_path(CapturePath::ManifestDir);
    /// ```
    pub fn with_capture_path(mut self, capture_path: CapturePath) -> Self {
        self.capture_path = capture_path;
        self
    }

    /// Number of consecutive frames captured by the automatic F9 keybind.
    ///
    /// Only available with the `consecutive_keybind` feature. Defaults to 3.
    #[cfg(feature = "consecutive_keybind")]
    pub fn with_consecutive_frames(mut self, frames: u32) -> Self {
        self.consecutive_frames = frames.max(1);
        self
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
        let mut renderdoc = match RenderDoc::new() {
            Ok(r) => r,
            Err(e) => {
                error!(
                    "RenderDoc could not be loaded (self-load: {}), not registering capture hook: {}",
                    loaded_here, e
                );
                return;
            }
        };

        // Redirect captures out of RenderDoc's default temp directory.
        if let Some(dir) = resolve_capture_dir(&self.capture_path) {
            if let Err(err) = std::fs::create_dir_all(&dir) {
                warn!(
                    "Could not create RenderDoc capture directory {}: {}",
                    dir.display(),
                    err
                );
            } else {
                let template = dir.join(capture_template_stem());
                // `V100` names this `set_log_file_path_template`; it is the
                // capture output template (RenderDoc appends `_frameN.rdc`).
                renderdoc.set_log_file_path_template(&template);
                info!(
                    "RenderDoc captures will be saved to {} (as <name>_frameN.rdc)",
                    template.display()
                );
            }
        }

        info!(
            "RenderDoc available, registering capture hook (loaded by app: {})",
            loaded_here
        );

        let frames_requested = Arc::new(AtomicU32::new(0));

        app.insert_resource(RenderDocTrigger {
            frames_requested: frames_requested.clone(),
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
            frames_requested,
            frames_remaining: 0,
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

        #[cfg(feature = "consecutive_keybind")]
        {
            // Avoid a double trigger if F10 was replaced by F9.
            if self.key_code != Some(KeyCode::F9) {
                let frames = self.consecutive_frames;
                app.add_systems(
                    PostUpdate,
                    move |keys: Res<ButtonInput<KeyCode>>, trigger: Res<RenderDocTrigger>| {
                        if keys.just_pressed(KeyCode::F9) {
                            trigger.capture_frames(frames);
                        }
                    },
                );
            }
        }
    }
}

/// Start a capture in `ExtractSchedule`. When several frames were requested,
/// this runs again on each following frame until the batch is exhausted.
fn start_capture(mut renderdoc: ResMut<RenderDocData>) {
    let requested = renderdoc.frames_requested.swap(0, Ordering::SeqCst);
    renderdoc.frames_remaining = renderdoc.frames_remaining.saturating_add(requested);
    if renderdoc.frames_remaining == 0 {
        return;
    }

    renderdoc.is_capture_active = true;
    let api = renderdoc.api.get_mut().unwrap();
    api.start_frame_capture(null(), null());
}

/// End this frame's capture after rendering, consuming one frame of the batch.
fn after_render_end_capture(mut renderdoc: ResMut<RenderDocData>) {
    if !renderdoc.is_capture_active {
        return;
    }

    renderdoc.is_capture_active = false;
    renderdoc.frames_remaining = renderdoc.frames_remaining.saturating_sub(1);

    let api = renderdoc.api.get_mut().unwrap();
    api.end_frame_capture(null(), null());
}
