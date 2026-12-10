//! Embedded Lua 5.4 runtime with per-module state isolation, live hot-reload, structured logs,
//! pub/sub integration, keyboard geometry queries, and compositor IR emission.

use crate::ir::{
    DrawCommand, FrameScene, KeyGlowCmd, KeyGlowShape, ParticleSpawnCmd, ShaderPassCmd, TextAlign,
    WaveFieldParams, WaveImpulseCmd,
};
use crate::manifest::CompositorStage;
use crate::registry::{DiscoveredModule, ModuleInstanceState};
use keyglass_bus::{
    topics, Broker, KeyboardGeometry, PublishOptions, SubscribeOptions, Subscription,
};
use mlua::{
    Function, HookTriggers, Lua, LuaOptions, LuaSerdeExt, StdLib, Table, UserData, UserDataMethods,
    Value as LuaValue, VmState,
};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::SystemTime;

const MAX_MODULE_LOGS: usize = 200;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModuleLogEntry {
    pub timestamp_ms: u64,
    pub level: String,
    pub message: String,
}

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<VecDeque<ModuleLogEntry>>>);

impl LogBuffer {
    fn push(&self, level: impl Into<String>, message: impl Into<String>) {
        let mut g = self.0.lock().unwrap();
        if g.len() >= MAX_MODULE_LOGS {
            g.pop_front();
        }
        g.push_back(ModuleLogEntry {
            timestamp_ms: keyglass_bus::now_unix_ms(),
            level: level.into(),
            message: message.into(),
        });
    }

    fn snapshot(&self) -> Vec<ModuleLogEntry> {
        self.0.lock().unwrap().iter().cloned().collect()
    }
}

pub fn parse_hex_color(hex: &str, fallback: [f32; 4]) -> [f32; 4] {
    let s = hex.trim().trim_start_matches('#');
    // Byte slicing below assumes one byte per character; a user-typed colour may not be ASCII.
    if !s.is_ascii() {
        return fallback;
    }
    match s.len() {
        6 => {
            let r = u8::from_str_radix(&s[0..2], 16).ok();
            let g = u8::from_str_radix(&s[2..4], 16).ok();
            let b = u8::from_str_radix(&s[4..6], 16).ok();
            if let (Some(r), Some(g), Some(b)) = (r, g, b) {
                return [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0];
            }
            fallback
        }
        8 => {
            let r = u8::from_str_radix(&s[0..2], 16).ok();
            let g = u8::from_str_radix(&s[2..4], 16).ok();
            let b = u8::from_str_radix(&s[4..6], 16).ok();
            let a = u8::from_str_radix(&s[6..8], 16).ok();
            if let (Some(r), Some(g), Some(b), Some(a)) = (r, g, b, a) {
                return [
                    r as f32 / 255.0,
                    g as f32 / 255.0,
                    b as f32 / 255.0,
                    a as f32 / 255.0,
                ];
            }
            fallback
        }
        _ => fallback,
    }
}

fn lua_color(val: Option<LuaValue>, fallback: [f32; 4]) -> [f32; 4] {
    let Some(val) = val else { return fallback };
    match val {
        LuaValue::String(s) => s
            .to_str()
            .map(|st| parse_hex_color(&st, fallback))
            .unwrap_or(fallback),
        LuaValue::Table(t) => {
            let r: f32 = t.get(1).unwrap_or(fallback[0]);
            let g: f32 = t.get(2).unwrap_or(fallback[1]);
            let b: f32 = t.get(3).unwrap_or(fallback[2]);
            let a: f32 = t.get(4).unwrap_or(1.0);
            [r, g, b, a]
        }
        _ => fallback,
    }
}

/// Portable image references name the effective module, not its install tier or a host path.
#[derive(Clone, Default)]
struct AssetLibrary {
    modules: Arc<RwLock<BTreeMap<String, PathBuf>>>,
    media: Option<PathBuf>,
}

impl AssetLibrary {
    fn resolve(&self, reference: &str) -> Option<PathBuf> {
        let (root, relative) = if let Some(name) = reference.strip_prefix("media://") {
            (self.media.clone()?, name)
        } else {
            let (id, path) = reference.strip_prefix("module://")?.split_once('/')?;
            (self.modules.read().unwrap().get(id)?.clone(), path)
        };
        // URI paths use '/' on every platform. Only resolve real files under the selected root,
        // including after resolving symlinks. Do not fall through to a shadowed module tier.
        if relative.contains(['\\', ':', '\0'])
            || relative
                .split('/')
                .any(|part| matches!(part, "" | "." | ".."))
        {
            return None;
        }
        let root = root.canonicalize().ok()?;
        let file = root.join(relative).canonicalize().ok()?;
        (file.starts_with(root) && file.is_file()).then_some(file)
    }
}

/// Per-frame render context handed to a Lua module's `on_render(ctx, stage)`.
struct RenderCtxHandle {
    module_id: String,
    module_dir: PathBuf,
    keyboard_bin: Option<String>,
    stage: CompositorStage,
    scene: Arc<Mutex<FrameScene>>,
}

impl RenderCtxHandle {
    fn push_draw(&self, cmd: DrawCommand) {
        let mut s = self.scene.lock().unwrap();
        match self.stage {
            CompositorStage::UnderKey => s.under_key_draws.push(cmd),
            CompositorStage::Tile => s.tile_draws.push(cmd),
            CompositorStage::WorldOverlay => s.world_overlay_draws.push(cmd),
            _ => s.world_overlay_draws.push(cmd),
        }
    }
}

impl UserData for RenderCtxHandle {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("clip", |_, this, (x, y, w, h): (f32, f32, f32, f32)| {
            this.push_draw(DrawCommand::Clip { x, y, w, h });
            Ok(())
        });
        methods.add_method("clear_clip", |_, this, ()| {
            this.push_draw(DrawCommand::ClearClip);
            Ok(())
        });
        methods.add_method(
            "rect",
            |_, this, (x, y, w, h, color): (f32, f32, f32, f32, Option<LuaValue>)| {
                this.push_draw(DrawCommand::Rect {
                    x,
                    y,
                    w,
                    h,
                    color: lua_color(color, [1.0, 1.0, 1.0, 1.0]),
                });
                Ok(())
            },
        );
        type RoundRectArgs = (
            f32,
            f32,
            f32,
            f32,
            f32,
            Option<LuaValue>,
            Option<f32>,
            Option<LuaValue>,
        );
        methods.add_method(
            "round_rect",
            |_, this, (x, y, w, h, radius, color, stroke_width, stroke_color): RoundRectArgs| {
                this.push_draw(DrawCommand::RoundRect {
                    x,
                    y,
                    w,
                    h,
                    radius,
                    color: lua_color(color, [0.1, 0.1, 0.15, 0.8]),
                    stroke_width: stroke_width.unwrap_or(0.0),
                    stroke_color: lua_color(stroke_color, [0.0, 0.0, 0.0, 0.0]),
                });
                Ok(())
            },
        );
        methods.add_method(
            "circle",
            |_,
             this,
             (cx, cy, r, color, stroke_width, stroke_color): (
                f32,
                f32,
                f32,
                Option<LuaValue>,
                Option<f32>,
                Option<LuaValue>,
            )| {
                this.push_draw(DrawCommand::Circle {
                    cx,
                    cy,
                    r,
                    color: lua_color(color, [1.0, 1.0, 1.0, 1.0]),
                    stroke_width: stroke_width.unwrap_or(0.0),
                    stroke_color: lua_color(stroke_color, [0.0, 0.0, 0.0, 0.0]),
                });
                Ok(())
            },
        );
        methods.add_method(
            "ellipse",
            |_, this, (cx, cy, rx, ry, color): (f32, f32, f32, f32, Option<LuaValue>)| {
                this.push_draw(DrawCommand::Ellipse {
                    cx,
                    cy,
                    rx,
                    ry,
                    color: lua_color(color, [1.0, 1.0, 1.0, 1.0]),
                });
                Ok(())
            },
        );
        methods.add_method(
            "line",
            |_,
             this,
             (x1, y1, x2, y2, width, color): (f32, f32, f32, f32, f32, Option<LuaValue>)| {
                this.push_draw(DrawCommand::Line {
                    x1,
                    y1,
                    x2,
                    y2,
                    width,
                    color: lua_color(color, [1.0, 1.0, 1.0, 1.0]),
                });
                Ok(())
            },
        );
        methods.add_method(
            "arc",
            |_,
             this,
             (cx, cy, r, start_deg, end_deg, width, color): (
                f32,
                f32,
                f32,
                f32,
                f32,
                f32,
                Option<LuaValue>,
            )| {
                this.push_draw(DrawCommand::Arc {
                    cx,
                    cy,
                    r,
                    start_deg,
                    end_deg,
                    width,
                    color: lua_color(color, [1.0, 1.0, 1.0, 1.0]),
                });
                Ok(())
            },
        );
        methods.add_method(
            "pie",
            |_,
             this,
             (cx, cy, r, start_deg, end_deg, color): (
                f32,
                f32,
                f32,
                f32,
                f32,
                Option<LuaValue>,
            )| {
                this.push_draw(DrawCommand::Pie {
                    cx,
                    cy,
                    r,
                    start_deg,
                    end_deg,
                    color: lua_color(color, [1.0, 1.0, 1.0, 1.0]),
                });
                Ok(())
            },
        );
        methods.add_method(
            "text",
            |_,
             this,
             (x, y, text, size, color, align): (
                f32,
                f32,
                String,
                f32,
                Option<LuaValue>,
                Option<String>,
            )| {
                let align = match align.as_deref() {
                    Some("center") => TextAlign::Center,
                    Some("right") => TextAlign::Right,
                    _ => TextAlign::Left,
                };
                this.push_draw(DrawCommand::Text {
                    x,
                    y,
                    text,
                    size,
                    color: lua_color(color, [1.0, 1.0, 1.0, 1.0]),
                    align,
                });
                Ok(())
            },
        );
        methods.add_method(
            "image",
            |_, this, (x, y, w, h, path, tint): (f32, f32, f32, f32, String, Option<LuaValue>)| {
                let resolved = if Path::new(&path).is_absolute() {
                    path
                } else {
                    this.module_dir.join(path).to_string_lossy().into_owned()
                };
                this.push_draw(DrawCommand::Image {
                    x,
                    y,
                    w,
                    h,
                    path: resolved,
                    tint: lua_color(tint, [1.0, 1.0, 1.0, 1.0]),
                });
                Ok(())
            },
        );
        methods.add_method(
            "key_glow",
            |_,
             this,
             (shape, cx, cy, w, h, radius_px, thickness_px, intensity, color): (
                String,
                f32,
                f32,
                f32,
                f32,
                f32,
                f32,
                f32,
                Option<LuaValue>,
            )| {
                let shape = match shape.as_str() {
                    "ring" => KeyGlowShape::Ring,
                    "ripple" => KeyGlowShape::Ripple,
                    "solid" => KeyGlowShape::Solid,
                    _ => KeyGlowShape::Glow,
                };
                this.scene.lock().unwrap().key_glows.push(KeyGlowCmd {
                    shape,
                    cx,
                    cy,
                    w,
                    h,
                    radius_px,
                    thickness_px,
                    intensity,
                    color: lua_color(color, [0.3, 0.85, 1.0, 1.0]),
                });
                Ok(())
            },
        );
        methods.add_method(
            "wave_params",
            |_,
             this,
             (damping, speed, refraction, specular, tint): (
                f32,
                f32,
                f32,
                f32,
                Option<LuaValue>,
            )| {
                let mut s = this.scene.lock().unwrap();
                s.distortion_enabled = true;
                s.wave_params = WaveFieldParams {
                    damping,
                    speed,
                    refraction_strength: refraction,
                    specular_strength: specular,
                    tint: lua_color(tint, [0.65, 0.88, 1.0, 1.0]),
                };
                Ok(())
            },
        );
        methods.add_method(
            "wave_impulse",
            |_, this, (x, y, radius, force): (f32, f32, f32, f32)| {
                let mut s = this.scene.lock().unwrap();
                s.distortion_enabled = true;
                s.wave_impulses.push(WaveImpulseCmd {
                    x,
                    y,
                    radius,
                    force,
                });
                Ok(())
            },
        );
        methods.add_method("spawn_particle", |_, this, tbl: Table| {
            let color = lua_color(tbl.get("color").ok(), [0.4, 0.9, 1.0, 1.0]);
            this.scene
                .lock()
                .unwrap()
                .particle_spawns
                .push(ParticleSpawnCmd {
                    x: tbl.get("x").unwrap_or(0.0),
                    y: tbl.get("y").unwrap_or(0.0),
                    vx: tbl.get("vx").unwrap_or(0.0),
                    vy: tbl.get("vy").unwrap_or(0.0),
                    radius_px: tbl.get("radius").unwrap_or(5.0),
                    life_ms: tbl.get("life_ms").unwrap_or(900.0),
                    color,
                    bounce_chance: tbl.get("bounce_chance").unwrap_or(0.55),
                    lens_refract: tbl.get("lens_refract").unwrap_or(1.45),
                    drag: tbl.get("drag").unwrap_or(0.985),
                });
            Ok(())
        });
        methods.add_method(
            "shader",
            |_,
             this,
             (rel_path, p0, p1, p2, p3): (
                String,
                Option<Table>,
                Option<Table>,
                Option<Table>,
                Option<Table>,
            )| {
                let p = Path::new(&rel_path);
                if rel_path.trim().is_empty()
                    || rel_path.contains('\0')
                    || !p
                        .components()
                        .all(|c| matches!(c, std::path::Component::Normal(_)))
                {
                    return Err(mlua::Error::RuntimeError(
                        "ctx:shader path must be a relative path inside the module directory"
                            .into(),
                    ));
                }
                let full_path = this.module_dir.join(p).to_string_lossy().into_owned();
                let to_vec4 = |t: Option<Table>| -> [f32; 4] {
                    match t {
                        Some(t) => [
                            t.get(1).unwrap_or(0.0),
                            t.get(2).unwrap_or(0.0),
                            t.get(3).unwrap_or(0.0),
                            t.get(4).unwrap_or(0.0),
                        ],
                        None => [0.0; 4],
                    }
                };
                let cmd = ShaderPassCmd {
                    module_id: this.module_id.clone(),
                    stage: this.stage,
                    shader_path: full_path,
                    params: [to_vec4(p0), to_vec4(p1), to_vec4(p2), to_vec4(p3)],
                };
                let mut s = this.scene.lock().unwrap();
                match this.stage {
                    CompositorStage::Background => s.background_shaders.push(cmd),
                    CompositorStage::Distortion => {
                        s.distortion_enabled = true;
                        s.distortion_shaders.push(cmd);
                    }
                    CompositorStage::UnderKey => s.under_key_shaders.push(cmd),
                    _ => {}
                }
                Ok(())
            },
        );
        methods.add_method("background_media", |_, this, path: String| {
            let full = if Path::new(&path).is_absolute() {
                path
            } else {
                this.module_dir.join(path).to_string_lossy().into_owned()
            };
            this.scene.lock().unwrap().background_media = Some(full);
            Ok(())
        });
        methods.add_method("stream_background", |_, this, stream_name: String| {
            let trimmed = stream_name.trim().to_string();
            if !trimmed.is_empty() {
                this.scene.lock().unwrap().background_stream = Some(trimmed);
            }
            Ok(())
        });
        methods.add_method(
            "stream_rect",
            |_, this, (x, y, w, h, stream_name, radius): (f32, f32, f32, f32, String, Option<f32>)| {
                let trimmed = stream_name.trim().to_string();
                if !trimmed.is_empty() && w > 2.0 && h > 2.0 {
                    this.scene.lock().unwrap().stream_overlays.push(
                        crate::ir::StreamOverlayCmd {
                            stream_name: trimmed,
                            x,
                            y,
                            w,
                            h,
                            radius: radius.unwrap_or(0.0),
                        },
                    );
                }
                Ok(())
            },
        );
        methods.add_method("background_dimming", |_, this, frac: f32| {
            this.scene.lock().unwrap().bg_dimming = frac.clamp(0.0, 0.9);
            Ok(())
        });
        methods.add_method("top_fade", |_, this, frac: f32| {
            this.scene.lock().unwrap().top_fade = frac.clamp(0.0, 0.85);
            Ok(())
        });
        methods.add_method("keep_layer", |_, this, ()| {
            this.scene.lock().unwrap().keep_under_key_layer = true;
            Ok(())
        });
        methods.add_method("keyboard_app", |_, this, opts: Table| {
            let active: bool = opts.get("active").unwrap_or(true);
            if !active {
                let mut s = this.scene.lock().unwrap();
                if s.keyboard_app
                    .as_ref()
                    .is_some_and(|a| a.module_id == this.module_id)
                {
                    s.keyboard_app = None;
                }
                return Ok(());
            }
            let Some(bin_rel) = this.keyboard_bin.clone() else {
                return Err(mlua::Error::RuntimeError(
                    "keyboard_app requires `[entrypoints] keyboard_bin` in module.toml".into(),
                ));
            };
            let mut args = Vec::new();
            if let Ok(t) = opts.get::<Table>("args") {
                for v in t.sequence_values::<String>().flatten() {
                    args.push(v);
                }
            }
            let mut rect = [0.0_f32, 0.0, 1920.0, 1080.0];
            if let Ok(rt) = opts.get::<Table>("rect") {
                rect[0] = rt.get("x").or_else(|_| rt.get(1)).unwrap_or(0.0);
                rect[1] = rt.get("y").or_else(|_| rt.get(2)).unwrap_or(0.0);
                rect[2] = rt.get("w").or_else(|_| rt.get(3)).unwrap_or(1920.0);
                rect[3] = rt.get("h").or_else(|_| rt.get(4)).unwrap_or(1080.0);
            }
            let pixelated: bool = opts.get("pixelated").unwrap_or(true);
            this.scene.lock().unwrap().keyboard_app = Some(crate::ir::KeyboardAppCmd {
                module_id: this.module_id.clone(),
                module_dir: this.module_dir.to_string_lossy().into_owned(),
                bin_rel,
                args,
                rect,
                pixelated,
            });
            Ok(())
        });
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModulePerfStats {
    pub id: String,
    pub last_us: u64,
    pub avg_us: u64,
    pub max_us: u64,
    pub events_last: u32,
}

struct LoadedLuaModule {
    discovered: DiscoveredModule,
    instance: ModuleInstanceState,
    lua: Lua,
    host_connected: Arc<AtomicBool>,
    subscriptions: Arc<Mutex<Vec<Subscription>>>,
    logs: LogBuffer,
    deadline: Arc<Mutex<Option<std::time::Instant>>>,
    net_state: Arc<Mutex<crate::net_bridge::ModuleNetState>>,
    script_mtime: Option<SystemTime>,
    manifest_mtime: Option<SystemTime>,
    healthy: bool,
    last_error: Option<String>,
    last_step_us: u64,
    ema_step_us: f64,
    max_step_us: u64,
    events_last: u32,
}

impl Drop for LoadedLuaModule {
    fn drop(&mut self) {
        if let Ok(mut ns) = self.net_state.lock() {
            ns.close_all();
        }
    }
}

fn file_mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok().and_then(|m| m.modified().ok())
}

/// The runtime uses the retained link state, not USB presence or app/stream telemetry.
fn host_is_connected(broker: &Broker) -> bool {
    broker
        .get_retained(topics::HOST_CONNECTION)
        .is_some_and(|msg| msg.payload.get("connected").and_then(JsonValue::as_bool) == Some(true))
}

fn system_time_zone() -> jiff::tz::TimeZone {
    use jiff::tz::TimeZone;
    #[cfg(target_os = "linux")]
    if std::env::var_os("TZ").is_none() {
        // The keyboard bridge atomically replaces this link. Follow it immediately, even
        // in a running display process (libc and Jiff both cache the system zone).
        if let Ok(path) = std::fs::read_link("/etc/localtime") {
            let s = path.to_string_lossy();
            let name = s
                .split_once("zoneinfo/")
                .map(|(_, rest)| rest.trim_start_matches('/'))
                .filter(|rest| !rest.is_empty());
            if let Some(tz) = name.and_then(|name| TimeZone::get(name).ok()) {
                return tz;
            }
        }
    }
    TimeZone::system()
}

impl LoadedLuaModule {
    fn load(
        discovered: DiscoveredModule,
        instance: ModuleInstanceState,
        broker: Broker,
        geometry: Arc<RwLock<KeyboardGeometry>>,
        host_network_enabled: bool,
        assets: AssetLibrary,
    ) -> Self {
        let logs = LogBuffer::default();
        let subscriptions: Arc<Mutex<Vec<Subscription>>> = Arc::new(Mutex::new(Vec::new()));
        let deadline: Arc<Mutex<Option<std::time::Instant>>> = Arc::new(Mutex::new(None));
        // Sandboxed Lua 5.4 VM: NO `io` library, NO `debug` library, NO `os.execute`/`os.remove`/
        // `os.rename`/`os.exit`, NO `dofile`/`loadfile`/`package.loadlib`!
        // Ensures `host_requirement = "none"` modules truly cannot execute host commands.
        let stdlib = StdLib::TABLE
            | StdLib::STRING
            | StdLib::MATH
            | StdLib::UTF8
            | StdLib::PACKAGE
            | StdLib::OS;
        let lua = Lua::new_with(stdlib, LuaOptions::default())
            .expect("failed to initialize sandboxed Lua 5.4 VM");
        // Cap per-module Lua heap so a runaway allocation cannot OOM the daemon or display.
        let _ = lua.set_memory_limit(64 * 1024 * 1024);

        // Strip dangerous globals, C loaders, bytecode loading & OS functions immediately after VM creation.
        {
            let g = lua.globals();
            let _ = g.set("dofile", LuaValue::Nil);
            let _ = g.set("loadfile", LuaValue::Nil);
            let _ = g.set("io", LuaValue::Nil);
            // Force `load()` to text-only ("t") so untrusted modules cannot supply crafted Lua bytecode.
            if let Ok(orig_load) = g.get::<Function>("load") {
                if let Ok(safe_load) = lua.create_function(
                    move |_,
                          (chunk, chunkname, _mode, env): (
                        LuaValue,
                        Option<String>,
                        Option<String>,
                        Option<LuaValue>,
                    )| {
                        match env {
                            Some(e) => {
                                orig_load.call::<mlua::MultiValue>((chunk, chunkname, "t", e))
                            }
                            None => orig_load.call::<mlua::MultiValue>((chunk, chunkname, "t")),
                        }
                    },
                ) {
                    let _ = g.set("load", safe_load);
                }
            }
            // Prevent `pcall` / `xpcall` from swallowing watchdog deadline aborts to keep looping.
            for call_name in ["pcall", "xpcall"] {
                if let Ok(orig_call) = g.get::<Function>(call_name) {
                    let dl_chk = deadline.clone();
                    if let Ok(safe_call) = lua.create_function(move |_, args: mlua::MultiValue| {
                        let res = orig_call.call::<mlua::MultiValue>(args)?;
                        if let Some(dl) = *dl_chk.lock().unwrap() {
                            if std::time::Instant::now() > dl {
                                return Err(mlua::Error::RuntimeError(
                                    "module exceeded execution budget (aborted by watchdog)".into(),
                                ));
                            }
                        }
                        Ok(res)
                    }) {
                        let _ = g.set(call_name, safe_call);
                    }
                }
            }
            if let Ok(pkg) = g.get::<Table>("package") {
                let _ = pkg.set("loadlib", LuaValue::Nil);
                let _ = pkg.set("cpath", "");
                // Remove Lua 5.4's C shared-library searchers (`searchers[3]` & `[4]`) so a module
                // can NEVER `dlopen()` a `.so`/`.dylib`/`.dll` via `require()`!
                if let Ok(searchers) = pkg.get::<Table>("searchers") {
                    let _ = searchers.set(2, LuaValue::Nil);
                    let _ = searchers.set(3, LuaValue::Nil);
                    let _ = searchers.set(4, LuaValue::Nil);
                }
            }
            if let Ok(os_tbl) = g.get::<Table>("os") {
                for forbidden in [
                    "execute",
                    "remove",
                    "rename",
                    "tmpname",
                    "exit",
                    "setlocale",
                ] {
                    let _ = os_tbl.set(forbidden, LuaValue::Nil);
                }
                // Restrict `os.getenv` strictly to user base dir vars (never secrets/tokens).
                if let Ok(safe_getenv) = lua.create_function(|_, key: String| {
                    if key == "HOME" || key == "LOCALAPPDATA" {
                        Ok(std::env::var(&key).ok())
                    } else {
                        Ok(None)
                    }
                }) {
                    let _ = os_tbl.set("getenv", safe_getenv);
                }
            }
        }

        // Execution-budget watchdog: aborts runaway loops (`while true do end`) after 150ms so
        // one broken module can never hang the keyboard display or daemon!
        let dl_hook = deadline.clone();
        lua.set_hook(
            HookTriggers::new().every_nth_instruction(100_000),
            move |_, _| {
                if let Some(dl) = *dl_hook.lock().unwrap() {
                    if std::time::Instant::now() > dl {
                        return Err(mlua::Error::RuntimeError(
                            "module exceeded 150ms execution budget (aborted by watchdog)".into(),
                        ));
                    }
                }
                Ok(VmState::Continue)
            },
        );

        let script_path = discovered
            .manifest
            .entrypoints
            .script
            .as_ref()
            .map(|s| discovered.path.join(s));
        let script_mtime = script_path.as_deref().and_then(file_mtime);
        let manifest_mtime = file_mtime(&discovered.path.join("module.toml"));

        let net_state = Arc::new(Mutex::new(crate::net_bridge::ModuleNetState::default()));
        let mut loaded = Self {
            discovered,
            instance,
            lua,
            host_connected: Arc::new(AtomicBool::new(host_is_connected(&broker))),
            subscriptions,
            logs,
            deadline,
            net_state,
            script_mtime,
            manifest_mtime,
            healthy: true,
            last_error: None,
            last_step_us: 0,
            ema_step_us: 0.0,
            max_step_us: 0,
            events_last: 0,
        };

        if let Err(e) = loaded.init_bindings(broker, geometry, host_network_enabled, assets) {
            loaded.record_error(format!("init_bindings failed: {e}"));
            return loaded;
        }

        if let Some(sp) = script_path {
            match std::fs::read_to_string(&sp) {
                Ok(code) => {
                    loaded.arm_watchdog(std::time::Duration::from_millis(300));
                    let load_res = loaded.lua.load(&code).set_name(sp.to_string_lossy()).exec();
                    loaded.clear_watchdog();
                    if let Err(e) = load_res {
                        loaded.record_error(format!("lua load error: {e}"));
                        return loaded;
                    }
                    if let Ok(on_init) = loaded.lua.globals().get::<Function>("on_init") {
                        loaded.arm_watchdog(std::time::Duration::from_millis(300));
                        let init_res = on_init.call::<()>(());
                        loaded.clear_watchdog();
                        if let Err(e) = init_res {
                            loaded.record_error(format!("on_init error: {e}"));
                        }
                    }
                }
                Err(e) => {
                    loaded.record_error(format!("failed to read script {}: {e}", sp.display()));
                }
            }
        }

        loaded
    }

    fn arm_watchdog(&self, budget: std::time::Duration) {
        *self.deadline.lock().unwrap() = Some(std::time::Instant::now() + budget);
    }

    fn clear_watchdog(&self) {
        *self.deadline.lock().unwrap() = None;
    }

    fn record_error(&mut self, msg: String) {
        self.healthy = false;
        self.logs.push("error", &msg);
        self.last_error = Some(msg);
    }

    fn init_bindings(
        &self,
        broker: Broker,
        geometry: Arc<RwLock<KeyboardGeometry>>,
        host_network_enabled: bool,
        assets: AssetLibrary,
    ) -> mlua::Result<()> {
        let globals = self.lua.globals();
        #[cfg(feature = "host-net")]
        if host_network_enabled && self.discovered.manifest.permissions.network {
            crate::net_bridge::install_net_table(&self.lua, self.net_state.clone())?;
        }
        #[cfg(not(feature = "host-net"))]
        let _ = host_network_enabled;

        // Pre-subscribe to manifest channels so modules receive events automatically.
        {
            let mut subs = self.subscriptions.lock().unwrap();
            for pat in &self.discovered.manifest.channels.subscribes {
                if let Ok(sub) = broker.subscribe(pat.clone(), SubscribeOptions::with_retained()) {
                    subs.push(sub);
                }
            }
        }

        let host_tbl = self.lua.create_table()?;
        let connected = self.host_connected.clone();
        host_tbl.set(
            "is_connected",
            self.lua
                .create_function(move |_, ()| Ok(connected.load(Ordering::Relaxed)))?,
        )?;
        globals.set("host", host_tbl)?;

        let clock_tbl = self.lua.create_table()?;
        clock_tbl.set(
            "local_time",
            self.lua.create_function(|_, ()| {
                let now = jiff::Timestamp::now();
                let offset = system_time_zone().to_offset(now).seconds();
                Ok((now.as_second(), offset))
            })?,
        )?;
        globals.set("clock", clock_tbl)?;

        // `bus` table
        let bus_tbl = self.lua.create_table()?;
        {
            let broker_pub = broker.clone();
            let mod_origin = format!("module:{}", self.discovered.manifest.id);
            bus_tbl.set(
                "publish",
                self.lua.create_function(
                    move |lua, (topic, payload, retain): (String, LuaValue, Option<bool>)| {
                        let json_val: JsonValue = lua.from_value(payload)?;
                        let opts = PublishOptions {
                            retain: retain.unwrap_or(false),
                            origin: Some(mod_origin.clone()),
                            ..Default::default()
                        };
                        broker_pub
                            .publish(topic, json_val, opts)
                            .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                        Ok(())
                    },
                )?,
            )?;
        }
        {
            let broker_sub = broker.clone();
            let subs_ref = self.subscriptions.clone();
            bus_tbl.set(
                "subscribe",
                self.lua.create_function(move |_, pattern: String| {
                    // Idempotent: subscribing to a pattern you already have is a no-op (so it
                    // doesn't replay retained messages again or pile up handles).
                    let mut subs = subs_ref.lock().unwrap();
                    if subs.iter().any(|s| s.pattern() == pattern) {
                        return Ok(false);
                    }
                    let sub = broker_sub
                        .subscribe(pattern, SubscribeOptions::with_retained())
                        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                    subs.push(sub);
                    Ok(true)
                })?,
            )?;
        }
        {
            // Drops this module's runtime subscription to exactly `pattern` (manifest
            // `channels.subscribes` patterns can't be dropped). Returns whether one was removed.
            let subs_ref = self.subscriptions.clone();
            let manifest_patterns: Vec<String> =
                self.discovered.manifest.channels.subscribes.clone();
            bus_tbl.set(
                "unsubscribe",
                self.lua.create_function(move |_, pattern: String| {
                    if manifest_patterns.contains(&pattern) {
                        return Ok(false);
                    }
                    let mut subs = subs_ref.lock().unwrap();
                    let before = subs.len();
                    subs.retain(|s| s.pattern() != pattern);
                    Ok(subs.len() != before)
                })?,
            )?;
        }
        {
            let broker_get = broker.clone();
            bus_tbl.set(
                "get",
                self.lua.create_function(move |lua, topic: String| {
                    match broker_get.get_retained(&topic) {
                        Some(msg) => lua.to_value(&msg.payload),
                        None => Ok(LuaValue::Nil),
                    }
                })?,
            )?;
        }
        {
            let broker_list = broker.clone();
            bus_tbl.set(
                "list",
                self.lua.create_function(move |lua, pattern: String| {
                    let list = broker_list
                        .query_retained(&pattern)
                        .map_err(|e| mlua::Error::RuntimeError(e.to_string()))?;
                    lua.to_value(&list)
                })?,
            )?;
        }
        globals.set("bus", bus_tbl)?;

        // `keyboard` table — reads through shared `RwLock<KeyboardGeometry>` so live optical
        // parallax updates (`ModuleRuntime::update_geometry`) immediately reflect in every
        // already-loaded Lua module's `keyboard.layout()`, `nearest_key()`, and `sample_sdf()`!
        let kb_tbl = self.lua.create_table()?;
        {
            let geom_ref = geometry.clone();
            kb_tbl.set(
                "layout",
                self.lua.create_function(move |lua, ()| {
                    let g = geom_ref.read().unwrap();
                    lua.to_value(&*g)
                })?,
            )?;
        }
        {
            let geom_ref = geometry.clone();
            kb_tbl.set(
                "nearest_key",
                self.lua.create_function(move |lua, (x, y): (f32, f32)| {
                    let g = geom_ref.read().unwrap();
                    match g.nearest_key(x, y) {
                        Some(k) => lua.to_value(k),
                        None => Ok(LuaValue::Nil),
                    }
                })?,
            )?;
        }
        {
            let geom_ref = geometry.clone();
            kb_tbl.set(
                "sample_sdf",
                self.lua.create_function(move |lua, (x, y): (f32, f32)| {
                    let g = geom_ref.read().unwrap();
                    let s = g.sample_key_sdf(x, y);
                    let t = lua.create_table()?;
                    t.set("dist", s.signed_distance_px)?;
                    t.set("nx", s.normal_x)?;
                    t.set("ny", s.normal_y)?;
                    t.set("key_index", s.nearest_key_index)?;
                    Ok(t)
                })?,
            )?;
        }
        globals.set("keyboard", kb_tbl)?;

        // Install a strict, Lua-text-only `require()` searcher confined strictly to this module's
        // canonical directory (and optional sibling `_shared` directory). Rejects `..`, symlinks
        // escaping those roots, binary bytecode, and native `.so`/`.dylib`/`.dll` C modules!
        if let Ok(pkg) = globals.get::<Table>("package") {
            let _ = pkg.set("cpath", "");
            let _ = pkg.set("path", "");
            let mut req_roots: Vec<std::path::PathBuf> = Vec::new();
            if let Ok(c) = std::fs::canonicalize(&self.discovered.path) {
                req_roots.push(c);
            }
            if let Some(shared) = self
                .discovered
                .path
                .parent()
                .map(|p| p.join("_shared"))
                .and_then(|p| std::fs::canonicalize(p).ok())
            {
                req_roots.push(shared);
            }
            if let Ok(searchers) = pkg.get::<Table>("searchers") {
                let confined_searcher = self.lua.create_function(move |lua, modname: String| {
                    if modname.is_empty()
                        || modname.contains("..")
                        || modname.contains('/')
                        || modname.contains('\\')
                        || modname.contains('\0')
                    {
                        return Ok(LuaValue::String(
                            lua.create_string("module name rejected by sandbox")?,
                        ));
                    }
                    let rel = modname.replace('.', "/");
                    let candidates_rel = [
                        format!("{rel}.lua"),
                        format!("{rel}/init.lua"),
                        format!("lib/{rel}.lua"),
                    ];
                    for root in &req_roots {
                        for crel in &candidates_rel {
                            let p = root.join(crel);
                            if let Ok(canon) = std::fs::canonicalize(&p) {
                                if canon.starts_with(root) && canon.is_file() {
                                    if let Ok(src) = std::fs::read_to_string(&canon) {
                                        let loader = lua
                                            .load(&src)
                                            .set_name(canon.to_string_lossy().as_ref())
                                            .set_mode(mlua::ChunkMode::Text)
                                            .into_function()?;
                                        return Ok(LuaValue::Function(loader));
                                    }
                                }
                            }
                        }
                    }
                    Ok(LuaValue::String(lua.create_string(format!(
                        "no sandboxed Lua module '{modname}'"
                    ))?))
                })?;
                let _ = searchers.set(2, confined_searcher);
                let _ = searchers.set(3, LuaValue::Nil);
                let _ = searchers.set(4, LuaValue::Nil);
            }
        }

        // `module` table
        let mod_tbl = self.lua.create_table()?;
        let mod_id = self.discovered.manifest.id.clone();
        let mod_dir = self.discovered.path.to_string_lossy().into_owned();
        let slot_pos = self.instance.effective_slot_pos();
        let default_span = self
            .discovered
            .manifest
            .top_bar
            .as_ref()
            .map(|t| t.default_span)
            .unwrap_or(1.0);
        let slot_span = self
            .instance
            .slot_span
            .unwrap_or(default_span)
            .clamp(0.5, 4.0);
        let fallback_hdr = geometry.read().unwrap().header_rect;

        // Merge manifest defaults with instance overrides.
        let mut merged_cfg = self.discovered.manifest.default_config();
        for (k, v) in &self.instance.config {
            merged_cfg.insert(k.clone(), v.clone());
        }
        let cfg_clone = merged_cfg.clone();
        let cfg_base_clone = merged_cfg.clone();

        mod_tbl.set(
            "id",
            self.lua.create_function(move |_, ()| Ok(mod_id.clone()))?,
        )?;
        mod_tbl.set(
            "dir",
            self.lua.create_function(move |_, ()| Ok(mod_dir.clone()))?,
        )?;
        mod_tbl.set(
            "resolve_asset",
            self.lua.create_function(move |_, reference: String| {
                Ok(assets
                    .resolve(&reference)
                    .map(|p| p.to_string_lossy().into_owned()))
            })?,
        )?;
        // Profile-aware `module.config()`: automatically overlays any per-profile setting
        // overrides from `profiles/active.module_overrides[mod_id]` on top of global config
        // (with automatic parent fall-through!), so ANY module supports per-profile config for free!
        {
            let broker_cfg = broker.clone();
            let my_id_cfg = self.discovered.manifest.id.clone();
            mod_tbl.set(
                "config",
                self.lua.create_function(move |lua, ()| {
                    let mut effective = cfg_clone.clone();
                    if let Some(pmsg) = broker_cfg.get_retained("profiles/active") {
                        if let Some(ov) = pmsg
                            .payload
                            .get("module_overrides")
                            .and_then(|m| m.get(&my_id_cfg))
                            .and_then(|v| v.as_object())
                        {
                            for (k, v) in ov {
                                effective.insert(k.clone(), v.clone());
                            }
                        }
                    }
                    lua.to_value(&effective)
                })?,
            )?;
        }
        mod_tbl.set(
            "base_config",
            self.lua
                .create_function(move |lua, ()| lua.to_value(&cfg_base_clone))?,
        )?;
        let slot_idx = slot_pos.map(|p| p.floor() as u8);
        mod_tbl.set("slot", self.lua.create_function(move |_, ()| Ok(slot_idx))?)?;
        mod_tbl.set(
            "slot_pos",
            self.lua.create_function(move |_, ()| Ok(slot_pos))?,
        )?;
        mod_tbl.set(
            "slot_span",
            self.lua.create_function(move |_, ()| Ok(slot_span))?,
        )?;
        {
            let broker_slot = broker.clone();
            let my_mod_id = self.discovered.manifest.id.clone();
            mod_tbl.set(
                "slot_rect",
                self.lua.create_function(move |lua, ()| {
                    // Per-App "Touch Bar" Context Override: if an active App Context rule specifies
                    // custom top-bar slots on `layout/top_bar/context_override`, follow it cleanly
                    // (showing widgets placed by that rule and hiding others) with zero widget changes!
                    let (eff_pos, eff_span) = if let Some(ov_msg) =
                        broker_slot.get_retained("layout/top_bar/context_override")
                    {
                        if ov_msg.payload.get("active").and_then(|v| v.as_bool()) == Some(true) {
                            let found = ov_msg
                                .payload
                                .get("slots")
                                .and_then(|v| v.as_array())
                                .and_then(|arr| {
                                    arr.iter().find_map(|entry| {
                                        let eid =
                                            entry.get("module_id").and_then(|v| v.as_str())?;
                                        if eid == my_mod_id {
                                            let p =
                                                entry.get("pos").and_then(|v| v.as_f64())? as f32;
                                            let sp = entry
                                                .get("span")
                                                .and_then(|v| v.as_f64())
                                                .unwrap_or(1.0)
                                                .clamp(0.5, 4.0)
                                                as f32;
                                            Some((Some(p), sp))
                                        } else {
                                            None
                                        }
                                    })
                                });
                            found.unwrap_or((None, slot_span))
                        } else {
                            (slot_pos, slot_span)
                        }
                    } else {
                        (slot_pos, slot_span)
                    };

                    // Exact pixel rect from `dock-top-bar`'s `layout/slots/top-bar`,
                    // supporting half-slot positioning (`0.0, 0.5, 1.0, ...`) and `0.5..4.0` spans!
                    if let Some(pos) = eff_pos {
                        let compute_rect = |hx: f32,
                                            hy: f32,
                                            hw: f32,
                                            hh: f32,
                                            count: f32,
                                            gap: f32,
                                            sw: f32|
                         -> keyglass_bus::RectPx {
                            let start = pos.clamp(0.0, (count - 0.5).max(0.0));
                            let end = (start + eff_span).min(count);
                            let span = (end - start).max(0.5);
                            let edge_x = |u: f32, is_right: bool| -> f32 {
                                let whole = u.floor();
                                let frac = u - whole;
                                if frac < 0.25 {
                                    // Clean integer slot boundary
                                    if is_right && whole >= 1.0 {
                                        hx + (whole - 1.0) * (sw + gap) + sw
                                    } else {
                                        hx + whole * (sw + gap)
                                    }
                                } else {
                                    // Half-slot boundary inside slot `whole` with a 10px breathing gap
                                    let slot_left = hx + whole * (sw + gap);
                                    if is_right {
                                        slot_left + sw * 0.5 - 5.0
                                    } else {
                                        slot_left + sw * 0.5 + 5.0
                                    }
                                }
                            };
                            let x0 = edge_x(start, false);
                            let x1 = edge_x(start + span, true).min(hx + hw);
                            keyglass_bus::RectPx {
                                x: x0,
                                y: hy,
                                w: (x1 - x0).max(60.0),
                                h: hh,
                            }
                        };

                        if let Some(msg) = broker_slot.get_retained("layout/slots/top-bar") {
                            let gap = msg
                                .payload
                                .get("gap")
                                .and_then(|v| v.as_f64())
                                .unwrap_or(89.4) as f32;
                            let sw = msg
                                .payload
                                .get("slot_w")
                                .and_then(|v| v.as_f64())
                                .unwrap_or(408.9) as f32;
                            let count = msg
                                .payload
                                .get("slot_count")
                                .and_then(|v| v.as_f64())
                                .unwrap_or(4.0) as f32;
                            if let Some(hr) = msg.payload.get("header_rect") {
                                let hx = hr.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                                let hy = hr.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                                let hw =
                                    hr.get("w").and_then(|v| v.as_f64()).unwrap_or(1904.0) as f32;
                                let hh =
                                    hr.get("h").and_then(|v| v.as_f64()).unwrap_or(180.0) as f32;
                                return lua.to_value(&compute_rect(hx, hy, hw, hh, count, gap, sw));
                            }
                        }
                        let gap = 89.4_f32;
                        let sw = (fallback_hdr.w - gap * 3.0) / 4.0;
                        return lua.to_value(&compute_rect(
                            fallback_hdr.x,
                            fallback_hdr.y,
                            fallback_hdr.w,
                            fallback_hdr.h,
                            4.0,
                            gap,
                            sw,
                        ));
                    }
                    Ok(LuaValue::Nil)
                })?,
            )?;
        }
        {
            let cfg_for_col = merged_cfg.clone();
            let broker_col = broker.clone();
            let my_id_col = self.discovered.manifest.id.clone();
            mod_tbl.set(
                "color",
                self.lua.create_function(
                    move |lua, (key, fallback_hex): (String, Option<String>)| {
                        let fb = fallback_hex
                            .as_deref()
                            .map(|h| parse_hex_color(h, [1.0, 1.0, 1.0, 1.0]))
                            .unwrap_or([1.0, 1.0, 1.0, 1.0]);
                        let prof_hex = broker_col.get_retained("profiles/active").and_then(|m| {
                            m.payload
                                .get("module_overrides")
                                .and_then(|o| o.get(&my_id_col))
                                .and_then(|o| o.get(&key))
                                .and_then(|v| v.as_str())
                                .map(str::to_string)
                        });
                        let hex_opt = prof_hex
                            .as_deref()
                            .or_else(|| cfg_for_col.get(&key).and_then(|v| v.as_str()));
                        let rgba = hex_opt.map(|h| parse_hex_color(h, fb)).unwrap_or(fb);
                        let t = lua.create_table()?;
                        t.set(1, rgba[0])?;
                        t.set(2, rgba[1])?;
                        t.set(3, rgba[2])?;
                        t.set(4, rgba[3])?;
                        Ok(t)
                    },
                )?,
            )?;
        }
        {
            let logs_ref = self.logs.clone();
            mod_tbl.set(
                "log",
                self.lua
                    .create_function(move |_, (level, msg): (String, String)| {
                        logs_ref.push(level, msg);
                        Ok(())
                    })?,
            )?;
        }
        globals.set("module", mod_tbl)?;

        // `json` + `fs.list_dir` helpers so Lua modules can read declarative data/packs directly!
        let json_tbl = self.lua.create_table()?;
        json_tbl.set(
            "decode",
            self.lua.create_function(|lua, text: String| {
                let val: serde_json::Value =
                    serde_json::from_str(&text).map_err(mlua::Error::external)?;
                lua.to_value(&val)
            })?,
        )?;
        json_tbl.set(
            "encode",
            self.lua.create_function(|lua, val: LuaValue| {
                let jv: serde_json::Value = lua.from_value(val)?;
                serde_json::to_string(&jv).map_err(mlua::Error::external)
            })?,
        )?;
        globals.set("json", json_tbl)?;

        // Build an explicit canonicalized allowlist of read-only directories for Lua `fs.*` so
        // sandboxed modules can read their own files, sibling module assets (`module://`), shortcut
        // packs, and user media — while NEVER reading `~/.ssh`, `/etc`, `desktop_token.txt`, or
        // `api_tokens.json`!
        let mut allowed_fs_roots: Vec<std::path::PathBuf> = Vec::new();
        let mut push_root = |p: std::path::PathBuf| {
            if let Ok(c) = std::fs::canonicalize(&p) {
                if !allowed_fs_roots.contains(&c) {
                    allowed_fs_roots.push(c);
                }
            }
        };
        push_root(self.discovered.path.clone());
        if let Some(parent) = self.discovered.path.parent() {
            // Allow sibling module assets (`module://<id>/<icon.png>`) and repo-relative `assets/shortcuts`
            push_root(parent.to_path_buf());
            if let Some(gp) = parent.parent() {
                push_root(gp.join("assets").join("shortcuts"));
                push_root(gp.join("modules"));
            }
        }
        // Device SoC roots
        push_root(std::path::PathBuf::from("/home/root/keyglass/v2/modules"));
        push_root(std::path::PathBuf::from("/home/root/keyglass/shortcuts"));
        push_root(std::path::PathBuf::from("/home/root/keyglass/media"));
        push_root(std::path::PathBuf::from(
            "/usr/lib/keyglass/display/modules",
        ));
        push_root(std::path::PathBuf::from(
            "/usr/lib/keyglass/display/shortcuts",
        ));
        // Host data & bundled app asset roots (explicitly NEVER `config/`!)
        if let Ok(home) = std::env::var("HOME") {
            let h = std::path::PathBuf::from(&home);
            push_root(h.join(".local/share/keyglass/v2/modules"));
            push_root(h.join(".local/share/keyglass/assets/shortcuts"));
            push_root(h.join(".local/share/keyglass/media"));
            push_root(
                h.join("Applications/Keyglass Studio.app/Contents/Resources/assets/shortcuts"),
            );
            push_root(h.join("Applications/Keyglass Studio.app/Contents/Resources/modules"));
        }
        if let Ok(la) = std::env::var("LOCALAPPDATA") {
            let base = std::path::PathBuf::from(&la).join("keyglass");
            push_root(base.join("v2").join("modules"));
            push_root(base.join("assets").join("shortcuts"));
            push_root(base.join("media"));
        }
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                push_root(dir.join("assets").join("shortcuts"));
                push_root(dir.join("modules"));
                if let Some(pp) = dir.parent() {
                    push_root(pp.join("Resources/assets/shortcuts"));
                    push_root(pp.join("Resources/modules"));
                }
            }
        }
        let mut allowed_exact_files: Vec<std::path::PathBuf> = Vec::new();
        for f in [
            Some(std::path::PathBuf::from(
                "/home/root/keyglass/v2/custom_shortcuts.json",
            )),
            std::env::var("HOME").ok().map(|h| {
                std::path::PathBuf::from(h)
                    .join(".local/share/keyglass/config/custom_shortcuts.json")
            }),
            std::env::var("LOCALAPPDATA").ok().map(|la| {
                std::path::PathBuf::from(la).join("keyglass/config/custom_shortcuts.json")
            }),
        ]
        .into_iter()
        .flatten()
        {
            if let Ok(c) = std::fs::canonicalize(&f) {
                allowed_exact_files.push(c);
            }
        }
        let allowed_roots = Arc::new(allowed_fs_roots);
        let allowed_files = Arc::new(allowed_exact_files);
        let is_allowed_path = {
            let roots = allowed_roots.clone();
            let files = allowed_files.clone();
            move |raw: &str| -> Option<std::path::PathBuf> {
                if raw.is_empty() || raw.contains('\0') {
                    return None;
                }
                let canon = std::fs::canonicalize(raw).ok()?;
                if roots.iter().any(|r| canon.starts_with(r)) || files.contains(&canon) {
                    Some(canon)
                } else {
                    None
                }
            }
        };

        let fs_tbl = self.lua.create_table()?;
        {
            let check = is_allowed_path.clone();
            fs_tbl.set(
                "list_dir",
                self.lua.create_function(move |lua, dir: String| {
                    let t = lua.create_table()?;
                    let Some(canon) = check(&dir) else {
                        return Ok(t);
                    };
                    if let Ok(rd) = std::fs::read_dir(&canon) {
                        let mut names: Vec<String> = rd
                            .flatten()
                            .filter_map(|e| e.file_name().into_string().ok())
                            .collect();
                        names.sort();
                        for (i, n) in names.into_iter().enumerate() {
                            t.set(i + 1, n)?;
                        }
                    }
                    Ok(t)
                })?,
            )?;
        }
        {
            let check = is_allowed_path.clone();
            fs_tbl.set(
                "exists",
                self.lua.create_function(move |_, path: String| {
                    Ok(check(&path).is_some_and(|p| p.is_file()))
                })?,
            )?;
        }
        {
            let check = is_allowed_path.clone();
            fs_tbl.set(
                "read_text",
                self.lua.create_function(move |_, path: String| {
                    let Some(canon) = check(&path) else {
                        return Ok(None);
                    };
                    // Cap read size at 2 MB to prevent memory exhaustion in Lua modules
                    let Ok(meta) = std::fs::metadata(&canon) else {
                        return Ok(None);
                    };
                    if !meta.is_file() || meta.len() > 2 * 1024 * 1024 {
                        return Ok(None);
                    }
                    Ok(std::fs::read_to_string(&canon).ok())
                })?,
            )?;
        }
        globals.set("fs", fs_tbl)?;

        // First-class `profile` API: gives EVERY module clean, read-only access to the active
        // profile, its inheritance fall-through chain, tags, host computer identity, and scoped
        // per-profile data without hardcoding any profile internals!
        let prof_tbl = self.lua.create_table()?;
        {
            let b = broker.clone();
            prof_tbl.set(
                "active",
                self.lua.create_function(move |lua, ()| {
                    match b.get_retained("profiles/active") {
                        Some(msg) => lua.to_value(&msg.payload),
                        None => Ok(LuaValue::Nil),
                    }
                })?,
            )?;
        }
        {
            let b = broker.clone();
            prof_tbl.set(
                "id",
                self.lua.create_function(move |_, ()| {
                    Ok(b.get_retained("profiles/active")
                        .and_then(|m| {
                            m.payload
                                .get("profile_id")
                                .and_then(|v| v.as_str())
                                .map(str::to_string)
                        })
                        .unwrap_or_else(|| "default".to_string()))
                })?,
            )?;
        }
        {
            let b = broker.clone();
            prof_tbl.set(
                "name",
                self.lua.create_function(move |_, ()| {
                    Ok(b.get_retained("profiles/active")
                        .and_then(|m| {
                            m.payload
                                .get("profile_name")
                                .and_then(|v| v.as_str())
                                .map(str::to_string)
                        })
                        .unwrap_or_else(|| "Default".to_string()))
                })?,
            )?;
        }
        {
            let b = broker.clone();
            prof_tbl.set(
                "chain",
                self.lua.create_function(move |lua, ()| {
                    let t = lua.create_table()?;
                    if let Some(msg) = b.get_retained("profiles/active") {
                        if let Some(arr) = msg.payload.get("chain").and_then(|v| v.as_array()) {
                            for (i, v) in arr.iter().enumerate() {
                                if let Some(s) = v.as_str() {
                                    t.set(i + 1, s)?;
                                }
                            }
                            return Ok(t);
                        }
                    }
                    t.set(1, "default")?;
                    Ok(t)
                })?,
            )?;
        }
        {
            let b = broker.clone();
            prof_tbl.set(
                "has_tag",
                self.lua.create_function(move |_, tag: String| {
                    let needle = tag.trim().to_ascii_lowercase();
                    let found = b
                        .get_retained("profiles/active")
                        .and_then(|m| m.payload.get("tags").and_then(|v| v.as_array()).cloned())
                        .map(|arr| {
                            arr.iter().any(|v| {
                                v.as_str().is_some_and(|s| s.eq_ignore_ascii_case(&needle))
                            })
                        })
                        .unwrap_or(false);
                    Ok(found)
                })?,
            )?;
        }
        {
            let b = broker.clone();
            prof_tbl.set(
                "host",
                self.lua.create_function(move |lua, ()| {
                    if let Some(msg) = b.get_retained("host/identity") {
                        return lua.to_value(&msg.payload);
                    }
                    if let Some(msg) = b.get_retained("profiles/active") {
                        if let Some(h) = msg.payload.get("host") {
                            return lua.to_value(h);
                        }
                    }
                    Ok(LuaValue::Nil)
                })?,
            )?;
        }
        {
            let b = broker.clone();
            let my_id = self.discovered.manifest.id.clone();
            prof_tbl.set(
                "data",
                self.lua.create_function(
                    move |lua, (key, fallback): (String, Option<LuaValue>)| {
                        if let Some(msg) = b.get_retained("profiles/active") {
                            if let Some(val) = msg
                                .payload
                                .get("module_overrides")
                                .and_then(|m| m.get(&my_id))
                                .and_then(|m| m.get(&key))
                            {
                                return lua.to_value(val);
                            }
                        }
                        Ok(fallback.unwrap_or(LuaValue::Nil))
                    },
                )?,
            )?;
        }
        globals.set("profile", prof_tbl)?;

        Ok(())
    }

    fn needs_hot_reload(&self) -> bool {
        let cur_manifest = file_mtime(&self.discovered.path.join("module.toml"));
        if cur_manifest != self.manifest_mtime {
            return true;
        }
        if let Some(script) = &self.discovered.manifest.entrypoints.script {
            let cur_script = file_mtime(&self.discovered.path.join(script));
            if cur_script != self.script_mtime {
                return true;
            }
        }
        false
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeModuleStatus {
    pub id: String,
    pub name: String,
    pub version: String,
    pub healthy: bool,
    pub last_error: Option<String>,
    pub slot: Option<u8>,
    pub stages: Vec<CompositorStage>,
}

/// Manages all enabled Lua visual/reactive modules, pumping bus events, hot-reloading changed
/// scripts, and producing a unified `FrameScene` for the GPU compositor each frame.
pub struct ModuleRuntime {
    assets: AssetLibrary,
    broker: Broker,
    geometry: Arc<RwLock<KeyboardGeometry>>,
    modules: BTreeMap<String, LoadedLuaModule>,
    host_network_enabled: bool,
    elapsed_sec: f32,
    tiles_dirty: bool,
    last_tile_render_ms: u64,
    last_tile_context_seq: (u64, u64),
    /// Each module's last tile output (draws, top fade, stream overlays), reused until it redraws.
    tile_cache: BTreeMap<String, (Vec<DrawCommand>, f32, Vec<crate::ir::StreamOverlayCmd>)>,
}

impl ModuleRuntime {
    pub fn new(broker: Broker, geometry: KeyboardGeometry) -> Self {
        Self {
            broker,
            geometry: Arc::new(RwLock::new(geometry)),
            assets: AssetLibrary::default(),
            modules: BTreeMap::new(),
            host_network_enabled: false,
            elapsed_sec: 0.0,
            tiles_dirty: true,
            last_tile_render_ms: 0,
            last_tile_context_seq: (0, 0),
            tile_cache: BTreeMap::new(),
        }
    }

    /// Enables opt-in host-side network APIs (`net.http`, `net.tcp_*`) ONLY for modules that
    /// declare `[permissions] network = true` in `module.toml`. Never enabled on keyboard display.
    pub fn with_host_network(mut self, enabled: bool) -> Self {
        self.host_network_enabled = enabled;
        self
    }

    /// The media library used for `media://` references, selected by the runtime's owner.
    pub fn with_media_dir(mut self, dir: PathBuf) -> Self {
        self.assets.media = Some(dir);
        self
    }

    pub fn geometry(&self) -> KeyboardGeometry {
        self.geometry.read().unwrap().clone()
    }

    /// Returns true if any healthy loaded module declares the given capability role in `provides`.
    pub fn has_role(&self, role: &str) -> bool {
        self.modules
            .values()
            .any(|m| m.healthy && m.discovered.manifest.provides.iter().any(|r| r == role))
    }

    /// Returns true if a specific module ID is currently loaded and healthy.
    pub fn has_module(&self, id: &str) -> bool {
        self.modules.get(id).is_some_and(|m| m.healthy)
    }

    pub fn update_geometry(&mut self, geometry: KeyboardGeometry) {
        {
            let mut g = self.geometry.write().unwrap();
            *g = geometry.clone();
        }
        let _ = self.broker.publish_typed(
            keyglass_bus::topics::KEYBOARD_GEOMETRY,
            &geometry,
            PublishOptions::retained(),
        );
    }

    /// Synchronizes loaded modules with discovered manifests and desired enable/slot/config state.
    pub fn sync_modules(
        &mut self,
        discovered: &BTreeMap<String, DiscoveredModule>,
        states: &BTreeMap<String, ModuleInstanceState>,
    ) {
        *self.assets.modules.write().unwrap() = discovered
            .iter()
            .map(|(id, dm)| (id.clone(), dm.path.clone()))
            .collect();
        // Remove disabled or deleted modules and purge their Erlang/MQTT LWT retained claims!
        let keep_ids: Vec<String> = discovered
            .keys()
            .filter(|id| states.get(*id).is_some_and(|s| s.enabled))
            .cloned()
            .collect();
        let removed_ids: Vec<String> = self
            .modules
            .keys()
            .filter(|id| !keep_ids.contains(id))
            .cloned()
            .collect();
        for rid in &removed_ids {
            self.broker.purge_origin(&format!("module:{rid}"));
        }
        if !removed_ids.is_empty() {
            self.tiles_dirty = true;
        }
        self.modules.retain(|id, _| keep_ids.contains(id));

        for id in keep_ids {
            let dm = &discovered[&id];
            let inst = states.get(&id).cloned().unwrap_or_default();
            let should_reload = match self.modules.get(&id) {
                None => true,
                Some(existing) => {
                    existing.instance != inst
                        || existing.discovered.path != dm.path
                        || existing.needs_hot_reload()
                }
            };
            if should_reload {
                self.tiles_dirty = true;
                // Drop any previous instance FIRST so open TCP/TLS sockets close cleanly before
                // the replacement instance opens a new connection (e.g. MQTT client_id handoff).
                self.modules.remove(&id);
                self.broker.purge_origin(&format!("module:{id}"));
                let loaded = LoadedLuaModule::load(
                    dm.clone(),
                    inst,
                    self.broker.clone(),
                    self.geometry.clone(),
                    self.host_network_enabled,
                    self.assets.clone(),
                );
                self.modules.insert(id, loaded);
            }
        }

        // Publish live top-bar occupancy so `dock-top-bar` draws smart dividers only between distinct widgets!
        let mut occupied: Vec<serde_json::Value> = self
            .modules
            .values()
            .filter_map(|m| {
                let start = m.instance.effective_slot_pos()?;
                let span = m.instance.slot_span.unwrap_or_else(|| {
                    m.discovered
                        .manifest
                        .top_bar
                        .as_ref()
                        .map(|t| t.default_span)
                        .unwrap_or(1.0)
                });
                Some(serde_json::json!({
                    "id": m.discovered.manifest.id,
                    "start": start,
                    "span": span.clamp(0.5, 4.0),
                }))
            })
            .collect();
        occupied.sort_by(|a, b| {
            let sa = a.get("start").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let sb = b.get("start").and_then(|v| v.as_f64()).unwrap_or(0.0);
            sa.partial_cmp(&sb).unwrap_or(std::cmp::Ordering::Equal)
        });
        let _ = self.broker.publish(
            "layout/top_bar/occupancy",
            serde_json::json!({ "items": occupied }),
            PublishOptions::retained().with_origin("runtime"),
        );
    }

    /// Checks on-disk mtimes and hot-reloads any edited module in place.
    pub fn check_hot_reload(&mut self) -> Vec<String> {
        let mut reloaded = Vec::new();
        let ids: Vec<String> = self
            .modules
            .iter()
            .filter(|(_, m)| m.needs_hot_reload())
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            if let Some(old) = self.modules.remove(&id) {
                self.tiles_dirty = true;
                let mut dm = old.discovered.clone();
                let inst = old.instance.clone();
                drop(old);
                self.broker.purge_origin(&format!("module:{id}"));
                if let Ok(fresh_manifest) = crate::manifest::ModuleManifest::load_from_dir(&dm.path)
                {
                    dm.manifest = fresh_manifest;
                }
                let loaded = LoadedLuaModule::load(
                    dm,
                    inst,
                    self.broker.clone(),
                    self.geometry.clone(),
                    self.host_network_enabled,
                    self.assets.clone(),
                );
                self.modules.insert(id.clone(), loaded);
                reloaded.push(id);
            }
        }
        reloaded
    }

    pub fn reload_module(&mut self, id: &str) -> bool {
        if let Some(old) = self.modules.remove(id) {
            self.tiles_dirty = true;
            let mut dm = old.discovered.clone();
            let inst = old.instance.clone();
            drop(old);
            self.broker.purge_origin(&format!("module:{id}"));
            if let Ok(fresh) = crate::manifest::ModuleManifest::load_from_dir(&dm.path) {
                dm.manifest = fresh;
            }
            let loaded = LoadedLuaModule::load(
                dm,
                inst,
                self.broker.clone(),
                self.geometry.clone(),
                self.host_network_enabled,
                self.assets.clone(),
            );
            self.modules.insert(id.to_string(), loaded);
            true
        } else {
            false
        }
    }

    /// Advances all modules by `dt_sec`, delivers queued bus events, and builds the `FrameScene`.
    pub fn step_frame(&mut self, dt_sec: f32, now_ms: u64) -> FrameScene {
        self.elapsed_sec += dt_sec;

        // 1. Deliver queued pub/sub events to every healthy module (and LWT-purge on crash!).
        let mut newly_crashed = Vec::new();
        let host_connected = host_is_connected(&self.broker);
        for (id, loaded) in self.modules.iter_mut() {
            loaded.last_step_us = 0;
            loaded.events_last = 0;
            if !loaded.healthy {
                continue;
            }
            let t0 = std::time::Instant::now();
            if loaded
                .host_connected
                .swap(host_connected, Ordering::Relaxed)
                != host_connected
            {
                self.tiles_dirty |= loaded
                    .discovered
                    .manifest
                    .stages
                    .contains(&CompositorStage::Tile);
                if let Ok(on_host_connection_changed) = loaded
                    .lua
                    .globals()
                    .get::<Function>("on_host_connection_changed")
                {
                    loaded.arm_watchdog(std::time::Duration::from_millis(150));
                    let result = on_host_connection_changed.call::<()>(host_connected);
                    loaded.clear_watchdog();
                    if let Err(e) = result {
                        loaded.record_error(format!("on_host_connection_changed error: {e}"));
                        newly_crashed.push(id.clone());
                        continue;
                    }
                }
            }
            let events: Vec<keyglass_bus::BusMessage> = {
                let subs = loaded.subscriptions.lock().unwrap();
                let mut all = Vec::new();
                for sub in subs.iter() {
                    all.extend(sub.drain());
                }
                all
            };
            loaded.events_last = events.len() as u32;
            if !events.is_empty() {
                if loaded
                    .discovered
                    .manifest
                    .stages
                    .contains(&CompositorStage::Tile)
                {
                    self.tiles_dirty = true;
                }
                if let Ok(on_event) = loaded.lua.globals().get::<Function>("on_event") {
                    for msg in events {
                        let lua_payload = match loaded.lua.to_value(&msg.payload) {
                            Ok(v) => v,
                            Err(e) => {
                                loaded.record_error(format!("event serialize error: {e}"));
                                newly_crashed.push(id.clone());
                                break;
                            }
                        };
                        let meta = match loaded.lua.create_table() {
                            Ok(t) => {
                                let _ = t.set("seq", msg.seq);
                                let _ = t.set("timestamp_ms", msg.timestamp_ms);
                                let _ = t.set("retain", msg.retain);
                                let _ = t.set("origin", msg.origin.clone());
                                t
                            }
                            Err(_) => continue,
                        };
                        loaded.arm_watchdog(std::time::Duration::from_millis(150));
                        let ev_res = on_event.call::<()>((msg.topic, lua_payload, meta));
                        loaded.clear_watchdog();
                        if let Err(e) = ev_res {
                            loaded.record_error(format!("on_event error: {e}"));
                            newly_crashed.push(id.clone());
                            break;
                        }
                    }
                }
            }
            loaded.last_step_us += t0.elapsed().as_micros() as u64;
        }

        // 2. Call `on_update(dt_sec, now_ms)` for every healthy module.
        let mut animating: BTreeSet<String> = BTreeSet::new();
        for (id, loaded) in self.modules.iter_mut() {
            if !loaded.healthy {
                continue;
            }
            if let Ok(on_update) = loaded.lua.globals().get::<Function>("on_update") {
                let t0 = std::time::Instant::now();
                loaded.arm_watchdog(std::time::Duration::from_millis(150));
                // Returning `true` redraws this module's tile this frame (smooth animation);
                // otherwise tiles redraw on events or every 200 ms.
                let upd_res = on_update.call::<LuaValue>((dt_sec, now_ms));
                loaded.clear_watchdog();
                loaded.last_step_us += t0.elapsed().as_micros() as u64;
                match upd_res {
                    Ok(LuaValue::Boolean(true)) => {
                        animating.insert(id.clone());
                    }
                    Ok(_) => {}
                    Err(e) => {
                        loaded.record_error(format!("on_update error: {e}"));
                        newly_crashed.push(id.clone());
                    }
                }
            }
        }
        for cid in newly_crashed {
            self.broker.purge_origin(&format!("module:{cid}"));
        }

        // 3. Collect render commands per stage in deterministic order.
        let scene = Arc::new(Mutex::new(FrameScene {
            time_sec: self.elapsed_sec,
            dt_sec,
            has_custom_keys_renderer: self.has_role("keys_renderer"),
            has_custom_dock: self.has_role("top_bar_dock"),
            ..Default::default()
        }));

        let stage_order = [
            CompositorStage::Background,
            CompositorStage::Distortion,
            CompositorStage::UnderKey,
            CompositorStage::Tile,
            CompositorStage::WorldOverlay,
        ];

        let cur_ctx_seq = (
            self.broker
                .get_retained("profiles/active")
                .map(|m| m.seq)
                .unwrap_or(0),
            self.broker
                .get_retained("layout/top_bar/context_override")
                .map(|m| m.seq)
                .unwrap_or(0),
        );
        if cur_ctx_seq != self.last_tile_context_seq {
            self.last_tile_context_seq = cur_ctx_seq;
            self.tiles_dirty = true;
        }
        let render_tiles_now = self.tiles_dirty
            || self.last_tile_render_ms == 0
            || now_ms.saturating_sub(self.last_tile_render_ms) >= 200;
        if render_tiles_now {
            self.tiles_dirty = false;
            self.last_tile_render_ms = now_ms;
        }

        let mut render_crashed: Vec<String> = Vec::new();
        for stage in stage_order {
            let stage_name = match stage {
                CompositorStage::Background => "background",
                CompositorStage::Distortion => "distortion",
                CompositorStage::UnderKey => "under_key",
                CompositorStage::Tile => "tile",
                CompositorStage::WorldOverlay => "world_overlay",
            };
            for (id, loaded) in self.modules.iter_mut() {
                if !loaded.healthy || !loaded.discovered.manifest.stages.contains(&stage) {
                    continue;
                }
                // Tiles: reuse a module's last output unless all tiles are due or it's animating.
                let tile = stage == CompositorStage::Tile;
                if tile && !render_tiles_now && !animating.contains(id) {
                    if let Some((draws, fade, streams)) = self.tile_cache.get(id) {
                        let mut s = scene.lock().unwrap();
                        s.tile_draws.extend(draws.iter().cloned());
                        s.top_fade = s.top_fade.max(*fade);
                        s.stream_overlays.extend(streams.iter().cloned());
                        continue;
                    }
                }
                let (prev_draws, prev_streams, prev_fade) = {
                    let s = scene.lock().unwrap();
                    (s.tile_draws.len(), s.stream_overlays.len(), s.top_fade)
                };
                if let Ok(on_render) = loaded.lua.globals().get::<Function>("on_render") {
                    let handle = RenderCtxHandle {
                        module_id: loaded.discovered.manifest.id.clone(),
                        module_dir: loaded.discovered.path.clone(),
                        keyboard_bin: loaded.discovered.manifest.entrypoints.keyboard_bin.clone(),
                        stage,
                        scene: scene.clone(),
                    };
                    let t0 = std::time::Instant::now();
                    loaded.arm_watchdog(std::time::Duration::from_millis(150));
                    let render_res = on_render.call::<()>((handle, stage_name));
                    loaded.clear_watchdog();
                    loaded.last_step_us += t0.elapsed().as_micros() as u64;
                    if let Err(e) = render_res {
                        loaded.record_error(format!("on_render({stage_name}) error: {e}"));
                        render_crashed.push(id.clone());
                    }
                }
                if tile {
                    let s = scene.lock().unwrap();
                    let fade = if s.top_fade > prev_fade {
                        s.top_fade
                    } else {
                        0.0
                    };
                    self.tile_cache.insert(
                        id.clone(),
                        (
                            s.tile_draws[prev_draws..].to_vec(),
                            fade,
                            s.stream_overlays[prev_streams..].to_vec(),
                        ),
                    );
                }
            }
        }
        if !render_crashed.is_empty() {
            for cid in render_crashed {
                self.broker.purge_origin(&format!("module:{cid}"));
            }
            let mut s = scene.lock().unwrap();
            s.has_custom_keys_renderer = self.has_role("keys_renderer");
            s.has_custom_dock = self.has_role("top_bar_dock");
        }

        for loaded in self.modules.values_mut() {
            let us = loaded.last_step_us;
            loaded.ema_step_us = if loaded.ema_step_us == 0.0 {
                us as f64
            } else {
                loaded.ema_step_us * 0.90 + (us as f64) * 0.10
            };
            if us > loaded.max_step_us {
                loaded.max_step_us = us;
            }
        }

        // Drain `FrameScene` out of the `Arc<Mutex<_>>` immediately instead of cloning when
        // Lua's GC still holds `RenderCtxHandle` userdata references. Leaving an empty
        // `FrameScene` inside the Arc prevents every frame's `Vec<DrawCommand>` buffers from
        // piling up on the Rust heap while Lua only sees an 80-byte userdata stub.
        let out_scene = std::mem::take(&mut *scene.lock().unwrap());
        out_scene
    }

    /// Returns per-module Lua execution timing statistics (sorted hottest-first) and resets
    /// the rolling window `max_us` peak so each profiler snapshot exposes fresh spikes.
    pub fn take_perf_snapshot(&mut self) -> Vec<ModulePerfStats> {
        let mut out: Vec<ModulePerfStats> = self
            .modules
            .values_mut()
            .map(|m| {
                let s = ModulePerfStats {
                    id: m.discovered.manifest.id.clone(),
                    last_us: m.last_step_us,
                    avg_us: m.ema_step_us.round() as u64,
                    max_us: m.max_step_us,
                    events_last: m.events_last,
                };
                m.max_step_us = 0;
                s
            })
            .collect();
        out.sort_by(|a, b| {
            b.max_us
                .cmp(&a.max_us)
                .then_with(|| b.avg_us.cmp(&a.avg_us))
        });
        out
    }

    pub fn statuses(&self) -> Vec<RuntimeModuleStatus> {
        self.modules
            .values()
            .map(|m| RuntimeModuleStatus {
                id: m.discovered.manifest.id.clone(),
                name: m.discovered.manifest.name.clone(),
                version: m.discovered.manifest.version.clone(),
                healthy: m.healthy,
                last_error: m.last_error.clone(),
                slot: m.instance.slot,
                stages: m.discovered.manifest.stages.clone(),
            })
            .collect()
    }

    pub fn module_logs(&self, id: &str) -> Vec<ModuleLogEntry> {
        self.modules
            .get(id)
            .map(|m| m.logs.snapshot())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod hex_color_tests {
    use super::parse_hex_color;

    #[test]
    fn a_non_ascii_colour_falls_back_instead_of_panicking() {
        let fb = [0.1, 0.2, 0.3, 1.0];
        assert_eq!(parse_hex_color("#ééé", fb), fb);
        assert_eq!(parse_hex_color("#ff00€", fb), fb);
        assert_eq!(parse_hex_color("#ff0000", fb), [1.0, 0.0, 0.0, 1.0]);
    }
}
