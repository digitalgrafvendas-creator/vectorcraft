//! Android `eframe` shell hosting [`VectorcraftApp`].

use std::io::Read as _;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use craft::host::{AppInfo, Files as _, Host, WriteIntent};
use craft::platform::clipboard::{ClipboardBackend, ClipboardError, ClipboardImage, Flavor, TEXT};
use craft::ui::InstallSpec;
use craft::ui::shell::embed;
use craft::window::system::SystemWindows;
use eframe::egui_wgpu::{WgpuConfiguration, WgpuSetup};
use egui::{Event, Key, Modifiers};
use vectorcraft_engine::Session;
use vectorcraft_engine::cmd::recovery::{FolderStore, RecoveryStore};
use vectorcraft_ui_egui::{Services, VectorcraftApp};
use winit::platform::android::activity::{AndroidApp, AndroidAppWaker};

use crate::files::AndroidFiles;
use crate::jni_bridge::{self, JniSafBridge};
use crate::stylus::{AndroidPointers, MotionBatch};

/// Global shell state shared between `eframe`'s UI thread and JNI callbacks from `VectorCraftActivity`.
pub struct ShellHub {
    pointers: Mutex<AndroidPointers>,
    ime_events: Mutex<Vec<Event>>,
    files: OnceLock<Arc<AndroidFiles>>,
    ctx: Mutex<Option<egui::Context>>,
    waker: Mutex<Option<AndroidAppWaker>>,
}

static HUB: OnceLock<Arc<ShellHub>> = OnceLock::new();

pub fn hub() -> Arc<ShellHub> {
    Arc::clone(HUB.get_or_init(|| {
        Arc::new(ShellHub {
            pointers: Mutex::new(AndroidPointers::default()),
            ime_events: Mutex::new(Vec::new()),
            files: OnceLock::new(),
            ctx: Mutex::new(None),
            waker: Mutex::new(None),
        })
    }))
}

impl ShellHub {
    pub fn set_waker(&self, waker: AndroidAppWaker) {
        *self.waker.lock().unwrap_or_else(|e| e.into_inner()) = Some(waker);
    }

    pub fn wake(&self) {
        if let Some(ctx) = self.ctx.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            ctx.request_repaint();
        }
        if let Some(waker) = self.waker.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            waker.wake();
        }
    }

    pub fn push_motion(&self, batch: MotionBatch) {
        self.pointers.lock().unwrap_or_else(|e| e.into_inner()).push_batch(batch);
        self.wake();
    }

    pub fn push_text_commit(&self, text: String) {
        if !text.is_empty() {
            self.ime_events.lock().unwrap_or_else(|e| e.into_inner()).push(Event::Text(text));
            self.wake();
        }
    }

    pub fn push_key(&self, key_code: i32, pressed: bool, meta_state: i32) {
        let Some(key) = android_key_to_egui(key_code) else {
            return;
        };
        let modifiers = android_meta_to_modifiers(meta_state);
        self.ime_events.lock().unwrap_or_else(|e| e.into_inner()).push(Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers,
        });
        self.wake();
    }

    pub fn files(&self) -> Option<&Arc<AndroidFiles>> {
        self.files.get()
    }
}

/// Start `eframe` on Android with Vulkan (and OpenGL ES fallback) and tablet services.
pub fn run_android(android_app: AndroidApp) -> Result<(), String> {
    let hub = hub();
    hub.set_waker(android_app.create_waker());

    let recovery_dir = android_app.internal_data_path().map(|p| p.join("recovery"));
    let mut wgpu_options = WgpuConfiguration::default();
    if let WgpuSetup::CreateNew(create) = &mut wgpu_options.wgpu_setup {
        create.instance_descriptor.backends = eframe::wgpu::Backends::VULKAN | eframe::wgpu::Backends::GL;
    }

    let options = eframe::NativeOptions { android_app: Some(android_app), wgpu_options, ..Default::default() };

    eframe::run_native(
        "VectorCraft",
        options,
        Box::new(move |cc| {
            let ctx = &cc.egui_ctx;
            *hub.ctx.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx.clone());

            let pen = hub.pointers.lock().unwrap_or_else(|e| e.into_inner()).pen_source();
            let spec = InstallSpec::new(craft::host::target::ShellInfo::current(), Arc::new(SystemWindows)).pen(pen.clone());
            embed::install(ctx, spec, &vectorcraft_ui_egui::ui_fonts()).map_err(|e| e.to_string())?;
            egui_extras::install_image_loaders(ctx);

            let wake_hub = Arc::clone(&hub);
            let files = Arc::new(AndroidFiles::new(Arc::new(JniSafBridge), Arc::new(move || wake_hub.wake())));
            let _ = hub.files.set(Arc::clone(&files));

            let host = Host::builder(AppInfo {
                id: vectorcraft_ui_egui::os_window::SETTINGS_APP_ID,
                name: vectorcraft_ui_egui::os_window::name(),
                version: vectorcraft_ui_egui::os_window::version(),
            })
            .i18n(vectorcraft_ui_egui::i18n::shared())
            .files(Arc::clone(&files) as Arc<dyn craft::host::Files>)
            .build();
            host.clone().install(ctx);

            let services = build_services(files, pen, recovery_dir);
            let mut app = VectorcraftApp::new(Session::new(), services);
            app.host = Arc::new(host);
            app.set_touch_screen(true);
            app.adopt_context(ctx);
            Ok(Box::new(AndroidShell { app, hub: Arc::clone(&hub), ime_open: false }))
        }),
    )
    .map_err(|e| format!("eframe android error: {e}"))
}

fn build_services(
    files: Arc<AndroidFiles>,
    pen: craft::ui::runtime::pen::PenSource,
    recovery_dir: Option<std::path::PathBuf>,
) -> Services {
    let write_files = Arc::clone(&files);
    let download_files = Arc::clone(&files);
    let recovery_store: Option<Arc<dyn RecoveryStore>> =
        recovery_dir.map(|dir| Arc::new(FolderStore::new(dir)) as Arc<dyn RecoveryStore>);

    Services {
        clipboard: Some(Box::new(AndroidClipboard::default())),
        pen: Some(pen),
        read: Some(Box::new(|p: &str| std::fs::read(p).map_err(|e| e.to_string()))),
        read_head: Some(Box::new(read_head)),
        write: Some(Box::new(move |p: &str, bytes: &[u8]| {
            write_files.write(Path::new(p), bytes, WriteIntent::Document).map(|_| ()).map_err(|e| e.to_string())
        })),
        exists: Some(Arc::new(|p: &str| Path::new(p).exists())),
        download: Some(Box::new(move |name: &str, bytes: &[u8]| download_files.save_detached(name, bytes.to_vec()))),
        recovery_store,
        ..Default::default()
    }
}

fn read_head(path: &str, max: usize) -> Result<Vec<u8>, String> {
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut out = Vec::with_capacity(max.min(64 * 1024));
    file.take(max as u64).read_to_end(&mut out).map_err(|e| e.to_string())?;
    Ok(out)
}

struct AndroidShell {
    app: VectorcraftApp,
    hub: Arc<ShellHub>,
    ime_open: bool,
}

impl eframe::App for AndroidShell {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.app.tick(ctx);
        embed::logic(ctx, || self.app.close_decision());
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        let ppp = ctx.pixels_per_point();
        let mut ptr_events = self.hub.pointers.lock().unwrap_or_else(|e| e.into_inner()).drain_events(ppp);
        raw.events.append(&mut ptr_events);
        let mut ime = self.hub.ime_events.lock().unwrap_or_else(|e| e.into_inner());
        raw.events.append(&mut *ime);
        drop(ime);

        self.app.raw_input(ctx, raw);
        embed::before_input(ctx, |out| self.app.frame_input(out));
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        embed::before_ui(ui.ctx(), frame);
        self.app.ui(ui);
        let wants_ime = ui.ctx().wants_keyboard_input();
        if wants_ime != self.ime_open {
            self.ime_open = wants_ime;
            jni_bridge::set_soft_keyboard_visible(wants_ime);
        }
    }
}

#[derive(Default)]
struct AndroidClipboard {
    fallback: Vec<Flavor>,
}

impl ClipboardBackend for AndroidClipboard {
    fn write(&mut self, flavors: &[Flavor]) -> Result<usize, ClipboardError> {
        self.fallback = flavors.to_vec();
        if let Some(text) = flavors.iter().find(|f| f.mime == TEXT) {
            let s = String::from_utf8_lossy(&text.data).into_owned();
            let _ = jni_bridge::set_clipboard_text(&s);
        }
        Ok(0)
    }

    fn read(&mut self, mimes: &[&str], limit: u64) -> Result<Option<Flavor>, ClipboardError> {
        for &mime in mimes {
            if let Some(f) = self.fallback.iter().find(|f| f.mime == mime && (f.data.len() as u64) <= limit) {
                return Ok(Some(f.clone()));
            }
            if mime == TEXT
                && let Some(text) = jni_bridge::get_clipboard_text()
            {
                let bytes = text.into_bytes();
                if (bytes.len() as u64) <= limit {
                    return Ok(Some(Flavor::new(TEXT, bytes)));
                }
            }
        }
        Ok(None)
    }

    fn read_image(&mut self, _limit: u64) -> Result<Option<ClipboardImage>, ClipboardError> {
        Ok(None)
    }

    fn has(&mut self, mimes: &[&str]) -> bool {
        mimes.iter().any(|m| self.fallback.iter().any(|f| f.mime == *m) || (*m == TEXT && jni_bridge::get_clipboard_text().is_some()))
    }
}

fn android_meta_to_modifiers(meta: i32) -> Modifiers {
    const META_ALT_ON: i32 = 0x02;
    const META_SHIFT_ON: i32 = 0x01;
    const META_CTRL_ON: i32 = 0x1000;
    let shift = (meta & META_SHIFT_ON) != 0;
    let alt = (meta & META_ALT_ON) != 0;
    let ctrl = (meta & META_CTRL_ON) != 0;
    Modifiers { alt, ctrl, shift, mac_cmd: ctrl, command: ctrl }
}

fn android_key_to_egui(code: i32) -> Option<Key> {
    match code {
        67 => Some(Key::Backspace),
        66 | 160 => Some(Key::Enter),
        61 => Some(Key::Tab),
        62 => Some(Key::Space),
        111 => Some(Key::Escape),
        112 => Some(Key::Delete),
        19 => Some(Key::ArrowUp),
        20 => Some(Key::ArrowDown),
        21 => Some(Key::ArrowLeft),
        22 => Some(Key::ArrowRight),
        122 => Some(Key::Home),
        123 => Some(Key::End),
        29..=54 => letter_key((code - 29) as u8),
        7..=16 => digit_key((code - 7) as u8),
        _ => None,
    }
}

fn letter_key(offset: u8) -> Option<Key> {
    match offset {
        0 => Some(Key::A),
        1 => Some(Key::B),
        2 => Some(Key::C),
        3 => Some(Key::D),
        4 => Some(Key::E),
        5 => Some(Key::F),
        6 => Some(Key::G),
        7 => Some(Key::H),
        8 => Some(Key::I),
        9 => Some(Key::J),
        10 => Some(Key::K),
        11 => Some(Key::L),
        12 => Some(Key::M),
        13 => Some(Key::N),
        14 => Some(Key::O),
        15 => Some(Key::P),
        16 => Some(Key::Q),
        17 => Some(Key::R),
        18 => Some(Key::S),
        19 => Some(Key::T),
        20 => Some(Key::U),
        21 => Some(Key::V),
        22 => Some(Key::W),
        23 => Some(Key::X),
        24 => Some(Key::Y),
        25 => Some(Key::Z),
        _ => None,
    }
}

fn digit_key(offset: u8) -> Option<Key> {
    match offset {
        0 => Some(Key::Num0),
        1 => Some(Key::Num1),
        2 => Some(Key::Num2),
        3 => Some(Key::Num3),
        4 => Some(Key::Num4),
        5 => Some(Key::Num5),
        6 => Some(Key::Num6),
        7 => Some(Key::Num7),
        8 => Some(Key::Num8),
        9 => Some(Key::Num9),
        _ => None,
    }
}
