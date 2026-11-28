# bevy-renderdoc-capture

Adds a keybind (F10 by default) for taking a RenderDoc capture around Bevy's
renderer. This is useful when RenderDoc cannot find the frame boundaries on its
own (e.g. VR / multi-pass setups).

## Usage

```rust,ignore
use bevy::prelude::*;
use bevy_renderdoc_capture::{enable_renderdoc_early, RenderDocPlugin};

fn main() {
    // Required: install RenderDoc's hooks BEFORE Bevy creates the wgpu/Vulkan
    // device. `RenderPlugin::build()` creates the device, so loading the DLL
    // from a plugin's `build()` is already too late.
    enable_renderdoc_early();

    let mut app = App::new();
    app.add_plugins(DefaultPlugins)
        .add_plugins(RenderDocPlugin)
        .run();
}
```

1. Add the crate as a dependency.
2. Call `enable_renderdoc_early()` as the very first thing in `main()`, before
   `App::new()`. If you launch through the RenderDoc UI, skip the call behind
   your own condition (for example an environment variable).
3. Add `RenderDocPlugin` to your app.
4. Press F10 (or your configured trigger key / use `RenderDocTrigger`).

### Why the early call is required

`RenderDoc` installs its graphics-API hooks when `renderdoc.dll` is loaded. A
Vulkan device created before that is invisible to it: the in-app API still
accepts `start_frame_capture` / `end_frame_capture` and F10 is delivered, but
no `.rdc` file is ever written. Bevy 0.20 creates the device in
`RenderPlugin::build()`, which runs before any plugin added afterwards, so the
library cannot do this for you from `RenderDocPlugin::build()`.

`enable_renderdoc_early()` is idempotent and looks for the DLL in
`RENDERDOC_PATH`, the standard Program Files locations, the executable's own
folder, and finally `PATH`. It keeps the handle mapped for the lifetime of the
process. On non-Windows targets it probes for `librenderdoc.so` instead.

## Where captures are saved

By default, `.rdc` files are written **next to the executable** (e.g.
`target/debug/my_game_frame42.rdc`) instead of RenderDoc's default
`%TEMP%\RenderDoc\`. RenderDoc appends `_frame<number>.rdc` to the path
template; the filename part is the executable's name.

Choose a different location with `CapturePath`:

```rust,ignore
use bevy_renderdoc_capture::{CapturePath, RenderDocPlugin};

// Project root (nearest ancestor of the exe containing Cargo.toml):
app.add_plugins(RenderDocPlugin::default()
    .with_capture_path(CapturePath::ManifestDir));

// An explicit folder (relative paths are resolved against the cwd):
app.add_plugins(RenderDocPlugin::default()
    .with_capture_path(CapturePath::Custom("captures".into())));

// Restore RenderDoc's own default (system temp):
app.add_plugins(RenderDocPlugin::default()
    .with_capture_path(CapturePath::RenderDocDefault));
```

## Consecutive frames

Useful when frames depend on each other (ping-pong targets, feedback effects).
`RenderDocTrigger::capture()` grabs one frame; `capture_frames(n)` grabs `n`
consecutive frames, one `.rdc` file each. Calls made while a batch is running
add to its remaining count.

```rust,ignore
use bevy::prelude::*;
use bevy_renderdoc_capture::RenderDocTrigger;

fn capture_three(trigger: Res<RenderDocTrigger>) {
    trigger.capture_frames(3);
}
```

Opt in to the `consecutive_keybind` feature to also get an automatic **F9**
keybind that captures 3 consecutive frames (F10 remains single-frame):

```toml
[dependencies]
bevy-renderdoc-capture = { version = "0.2", features = ["consecutive_keybind"] }
```

The count is configurable:

```rust,ignore
app.add_plugins(RenderDocPlugin::default().with_consecutive_frames(5));
```

`with_consecutive_frames` only exists with the feature enabled. If you set the
primary trigger key to F9, the automatic F9 keybind is skipped to avoid a
double capture.
