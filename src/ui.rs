#[cfg(target_os = "macos")]
use crate::permissions::{self, Missing, Settings};
use crate::{
    network::{self, Shared, State},
    pair::Config,
    update::{self, Prepared},
};
use anyhow::{Context, Result};
use eframe::egui::{self, Color32, RichText, ViewportCommand as View};
use semver::Version;
#[cfg(target_os = "macos")]
use std::time::Instant;
use std::{
    process::ChildStdin,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Duration,
};
use tray_icon::{
    TrayIcon, TrayIconBuilder,
    menu::{Menu, MenuEvent, MenuItem},
};

const BLUE: Color32 = Color32::from_rgb(0, 102, 204);
const GREEN: Color32 = Color32::from_rgb(25, 116, 61);
const MUTED: Color32 = Color32::from_rgb(105, 105, 110);
const RULE: Color32 = Color32::from_rgb(225, 225, 230);
const QUIT_FROM_TRAY: &str = "macwin.quit_from_tray";
const CHECK_UPDATE: &str = "macwin.check_update";
const INK: Color32 = Color32::from_rgb(29, 29, 31);
fn fonts(ctx: &egui::Context) {
    use font_kit::{handle::Handle, source::SystemSource};
    let db = SystemSource::new();
    let mut defs = egui::FontDefinitions::default();
    for family in [
        "PingFang SC",
        "Microsoft YaHei",
        "Hiragino Sans GB",
        "SimHei",
        "SimSun",
    ] {
        let Ok(handle) = db.select_best_match(
            &[font_kit::family_name::FamilyName::Title(family.into())],
            &Default::default(),
        ) else {
            continue;
        };
        let (bytes, index) = match handle {
            Handle::Path { path, font_index } => {
                let Ok(b) = std::fs::read(path) else { continue };
                (b, font_index)
            }
            Handle::Memory { bytes, font_index } => (bytes.as_ref().clone(), font_index),
        };
        let mut data = egui::FontData::from_owned(bytes);
        data.index = index;
        defs.font_data.insert("zh".into(), Arc::new(data));
        for list in defs.families.values_mut() {
            list.push("zh".into())
        }
        ctx.set_fonts(defs);
        break;
    }
}
fn icon() -> image::RgbaImage {
    image::load_from_memory_with_format(
        include_bytes!("../assets/macwin.png"),
        image::ImageFormat::Png,
    )
    .expect("bundled MacWin icon must be a PNG")
    .into_rgba8()
}
pub fn show(ctx: &egui::Context) {
    ctx.send_viewport_cmd(View::Visible(true));
    ctx.send_viewport_cmd(View::Minimized(false));
    ctx.send_viewport_cmd(View::Focus);
    ctx.request_repaint();
}
#[cfg(windows)]
thread_local! {
    static WINDOWS_TRAY: std::cell::OnceCell<TrayIcon> = const { std::cell::OnceCell::new() };
}

fn tray(ctx: egui::Context) -> Result<TrayIcon> {
    let menu = Menu::new();
    menu.append(&MenuItem::with_id("show", "打开 MacWin", true, None))?;
    menu.append(&MenuItem::with_id("update", "检查更新…", true, None))?;
    menu.append(&MenuItem::with_id("exit", "退出并停止共享", true, None))?;
    MenuEvent::set_event_handler(Some(move |evt: MenuEvent| {
        if evt.id.as_ref() == "show" {
            show(&ctx)
        } else if evt.id.as_ref() == "update" {
            ctx.data_mut(|data| data.insert_temp(egui::Id::new(CHECK_UPDATE), true));
            show(&ctx);
        } else if evt.id.as_ref() == "exit" {
            // Windows 隐藏窗口可能不再重绘。直接从菜单线程退出，
            // 父进程关闭 stdin 管道后，--session 也会停止。
            #[cfg(windows)]
            {
                WINDOWS_TRAY.with(|slot| {
                    if let Some(icon) = slot.get() {
                        let _ = icon.set_visible(false);
                    }
                });
                std::process::exit(0);
            }
            #[cfg(not(windows))]
            {
                ctx.data_mut(|data| data.insert_temp(egui::Id::new(QUIT_FROM_TRAY), true));
                ctx.send_viewport_cmd(View::Close);
                ctx.request_repaint();
            }
        }
    }));
    let artwork = icon();
    let mut icon = if cfg!(target_os = "macos") {
        let height = artwork.height() * 5 / 8;
        let cropped = image::imageops::crop_imm(
            &artwork,
            0,
            (artwork.height() - height) / 2,
            artwork.width(),
            height,
        );
        image::imageops::resize(
            &cropped.to_image(),
            48,
            30,
            image::imageops::FilterType::Lanczos3,
        )
    } else {
        image::imageops::resize(&artwork, 32, 32, image::imageops::FilterType::Lanczos3)
    };
    if cfg!(target_os = "macos") {
        // A monochrome alpha template lets the menu bar apply the current appearance.
        for pixel in icon.pixels_mut() {
            *pixel = image::Rgba([0, 0, 0, pixel[3]]);
        }
    }
    let (icon_width, icon_height) = icon.dimensions();
    Ok(TrayIconBuilder::new()
        .with_icon_as_template(cfg!(target_os = "macos"))
        .with_tooltip("MacWin")
        .with_menu(Box::new(menu))
        .with_icon(tray_icon::Icon::from_rgba(
            icon.into_raw(),
            icon_width,
            icon_height,
        )?)
        .build()?)
}
// A per-user, per-session lock also works between elevated and normal launches.
// The second launch may only ask to reveal the UI. Never accept commands or paths.
#[cfg(windows)]
fn claim_window(dir: &std::path::Path) -> Result<Option<(std::fs::File, std::path::PathBuf)>> {
    use windows_sys::Win32::System::{
        RemoteDesktop::ProcessIdToSessionId, Threading::GetCurrentProcessId,
    };
    let mut id = 0;
    if unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut id) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    std::fs::create_dir_all(dir)?;
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(format!("window-{id}.lock")))?;
    let signal = dir.join(format!("show-{id}"));
    match lock.try_lock() {
        Ok(()) => Ok(Some((lock, signal))),
        Err(std::fs::TryLockError::WouldBlock) => {
            match std::fs::create_dir(signal) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
                Err(e) => return Err(e.into()),
            }
            Ok(None)
        }
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

pub fn open() -> Result<()> {
    let path = directories::ProjectDirs::from("dev", "MacWin", "MacWin")
        .context("配置目录不可用")?
        .config_dir()
        .join("device.json");
    #[cfg(windows)]
    let Some((_window_lock, signal)) = claim_window(path.parent().unwrap())? else {
        return Ok(());
    };
    let cfg = Config::load(&path)?;
    let ip = cfg
        .peer
        .as_ref()
        .map(|p| p.ip.to_string())
        .unwrap_or_default();
    let active = if cfg.peer.is_some() {
        cfg.auto
    } else {
        !cfg.client
    };
    let status = if !active {
        "未连接"
    } else if cfg.client {
        "正在连接"
    } else {
        "等待主控端"
    };
    let state = Arc::new(Mutex::new(State {
        cfg,
        path,
        devices: vec![],
        local: String::new(),
        status: status.into(),
        online: false,
        input_pending: false,
        #[cfg(target_os = "macos")]
        input_permission_blocked: false,
        active,
        ip,
        generation: 0,
        prompt: None,
        error: String::new(),
    }));
    let window_icon =
        image::imageops::resize(&icon(), 64, 64, image::imageops::FilterType::Lanczos3);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("MacWin")
            .with_title_shown(!cfg!(target_os = "macos"))
            .with_inner_size([520., 485.])
            .with_min_inner_size([470., 390.])
            .with_icon(egui::IconData {
                rgba: window_icon.into_raw(),
                width: 64,
                height: 64,
            }),
        ..Default::default()
    };
    eframe::run_native(
        "MacWin",
        options,
        Box::new(move |cc| {
            let ctx = &cc.egui_ctx;
            #[cfg(windows)]
            {
                let ctx = ctx.clone();
                std::thread::spawn(move || {
                    loop {
                        if signal.is_dir() && std::fs::remove_dir(&signal).is_ok() {
                            show(&ctx);
                        }
                        std::thread::sleep(std::time::Duration::from_millis(400));
                    }
                });
            }
            fonts(ctx);
            let mut v = egui::Visuals::light();
            v.panel_fill = Color32::from_rgb(245, 245, 247);
            v.override_text_color = Some(INK);
            v.selection.bg_fill = Color32::from_rgb(222, 236, 255);
            v.selection.stroke.color = BLUE;
            ctx.set_visuals(v);
            ctx.style_mut(|s| {
                s.spacing.item_spacing = egui::vec2(10., 9.);
                s.spacing.button_padding = egui::vec2(12., 6.);
                for f in s.text_styles.values_mut() {
                    f.size += 1.5
                }
            });
            let exe = std::env::current_exe()?;
            let path = exe.to_str().unwrap_or_default();
            #[cfg(windows)]
            let quoted = format!("\"{path}\"");
            #[cfg(windows)]
            let path = quoted.as_str();
            let launcher = auto_launch::AutoLaunchBuilder::new()
                .set_app_name("MacWin")
                .set_app_path(path)
                .set_use_launch_agent(true)
                .build()?;
            let boot = launcher.is_enabled().unwrap_or(false);
            let tray = tray(ctx.clone()).ok();
            #[cfg(windows)]
            if let Some(icon) = &tray {
                WINDOWS_TRAY.with(|slot| {
                    let _ = slot.set(icon.clone());
                });
            }
            network::start(state.clone(), ctx.clone());
            Ok(Box::new(App {
                state,
                launcher,
                boot,
                tray,
                forget: false,
                update_open: false,
                updater: UpdateView::Idle,
                update_exit: None,
                #[cfg(target_os = "macos")]
                input_permissions: None,
                #[cfg(target_os = "macos")]
                permission_request: None,
            }))
        }),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))
}
struct App {
    state: Shared,
    launcher: auto_launch::AutoLaunch,
    boot: bool,
    tray: Option<TrayIcon>,
    forget: bool,
    update_open: bool,
    updater: UpdateView,
    update_exit: Option<ChildStdin>,
    #[cfg(target_os = "macos")]
    input_permissions: Option<(bool, Missing, Instant)>,
    #[cfg(target_os = "macos")]
    permission_request: Option<mpsc::Receiver<Result<()>>>,
}

enum UpdateView {
    Idle,
    Checking(mpsc::Receiver<Result<Option<Version>>>),
    Latest,
    Available(Version),
    Downloading(mpsc::Receiver<Result<Prepared>>),
    Ready(Prepared),
    Failed(String),
}

fn in_background<T: Send + 'static>(
    ctx: &egui::Context,
    task: impl FnOnce() -> Result<T> + Send + 'static,
) -> mpsc::Receiver<Result<T>> {
    let (sender, receiver) = mpsc::channel();
    let ctx = ctx.clone();
    thread::spawn(move || {
        let _ = sender.send(task());
        ctx.request_repaint();
    });
    receiver
}

fn open_update(ctx: &egui::Context) -> bool {
    ctx.data_mut(|data| {
        let id = egui::Id::new(CHECK_UPDATE);
        let clicked = data.get_temp::<bool>(id).unwrap_or(false);
        if clicked {
            data.remove::<bool>(id);
        }
        clicked
    })
}

fn device(ui: &mut egui::Ui, name: &str, ip: &str, local: bool) {
    let tint = if local { BLUE } else { MUTED };
    egui::Frame::new()
        .fill(Color32::from_rgb(248, 248, 250))
        .corner_radius(10)
        .inner_margin(10)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical_centered(|ui| {
                let (space, _) = ui.allocate_exact_size(egui::vec2(40., 27.), egui::Sense::hover());
                let screen = egui::Rect::from_center_size(
                    space.center() - egui::vec2(0., 2.),
                    egui::vec2(31., 20.),
                );
                let stroke = egui::Stroke::new(1.5_f32, tint);
                ui.painter()
                    .rect_stroke(screen, 3, stroke, egui::StrokeKind::Inside);
                let base = screen.center_bottom() + egui::vec2(0., 3.);
                ui.painter().line_segment(
                    [base - egui::vec2(18., 0.), base + egui::vec2(18., 0.)],
                    stroke,
                );
                ui.strong(name);
                ui.label(RichText::new(ip).small().color(MUTED));
            });
        });
}

fn topology(ui: &mut egui::Ui, s: &State) {
    let local_os = if cfg!(target_os = "macos") {
        "本机 · Mac"
    } else {
        "本机 · Windows"
    };
    let peer_name = s
        .cfg
        .peer
        .as_ref()
        .and_then(|peer| s.devices.iter().find(|device| device.ip == peer.ip))
        .map_or("对方设备", |device| device.name.as_str());
    let local = (local_os, s.local.as_str(), true);
    let peer = (peer_name, s.ip.as_str(), false);
    let items = if s.cfg.client && !s.cfg.right {
        [peer, local]
    } else {
        [local, peer]
    };
    ui.columns(2, |columns| {
        for (column, (name, ip, local)) in columns.iter_mut().zip(items) {
            device(column, name, if ip.is_empty() { "—" } else { ip }, local);
        }
    });
}

fn card(ui: &mut egui::Ui, content: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(Color32::WHITE)
        .corner_radius(12)
        .inner_margin(16)
        .stroke(egui::Stroke::new(1_f32, RULE))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            content(ui);
        });
}
fn action(text: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(text).color(Color32::WHITE).strong())
        .fill(BLUE)
        .min_size(egui::vec2(110., 34.))
}
impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        if self.tray.is_some()
            && ctx.input(|input| input.viewport().close_requested())
            && !ctx.data(|data| {
                data.get_temp::<bool>(egui::Id::new(QUIT_FROM_TRAY))
                    .unwrap_or(false)
            })
        {
            ctx.send_viewport_cmd(View::CancelClose);
            ctx.send_viewport_cmd(View::Visible(false));
            return;
        }
        if open_update(ctx) {
            if !matches!(
                self.updater,
                UpdateView::Checking(_) | UpdateView::Downloading(_) | UpdateView::Ready(_)
            ) {
                self.updater = UpdateView::Checking(in_background(ctx, update::check));
            }
            self.update_open = true;
        }
        ctx.request_repaint_after(Duration::from_millis(650));
        let shared = self.state.clone();
        let mut s = shared.lock().unwrap();
        #[cfg(target_os = "macos")]
        self.refresh_input_permissions(&mut s);
        let frame = egui::Frame::central_panel(&ctx.style()).inner_margin(20);
        egui::CentralPanel::default().frame(frame).show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                self.content(ctx, ui, &mut s);
            });
        });
        drop(s);
        self.update_dialog(ctx);
    }
}
impl App {
    fn update_dialog(&mut self, ctx: &egui::Context) {
        match &self.updater {
            UpdateView::Checking(receiver) => match receiver.try_recv() {
                Ok(Ok(Some(version))) => self.updater = UpdateView::Available(version),
                Ok(Ok(None)) => self.updater = UpdateView::Latest,
                Ok(Err(e)) => self.updater = UpdateView::Failed(format!("{e:#}")),
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.updater = UpdateView::Failed("检查更新中断".into())
                }
                Err(mpsc::TryRecvError::Empty) => {}
            },
            UpdateView::Downloading(receiver) => match receiver.try_recv() {
                Ok(Ok(prepared)) => self.updater = UpdateView::Ready(prepared),
                Ok(Err(e)) => self.updater = UpdateView::Failed(format!("{e:#}")),
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.updater = UpdateView::Failed("下载中断".into())
                }
                Err(mpsc::TryRecvError::Empty) => {}
            },
            _ => {}
        }
        let mut install = false;
        egui::Window::new("MacWin 更新")
            .open(&mut self.update_open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0., 0.])
            .show(ctx, |ui| {
                ui.label(format!("当前版本 {}", update::CURRENT_VERSION));
                match &self.updater {
                    UpdateView::Idle => {}
                    UpdateView::Checking(_) => {
                        ui.spinner();
                        ui.label("正在检查…");
                    }
                    UpdateView::Latest => {
                        ui.label("已是最新版本");
                    }
                    UpdateView::Available(version) => {
                        ui.label(format!("新版本 {version}"));
                        if ui.add(action("下载更新")).clicked() {
                            let version = version.clone();
                            self.updater = UpdateView::Downloading(in_background(ctx, move || {
                                update::prepare(&version)
                            }));
                        }
                    }
                    UpdateView::Downloading(_) => {
                        ui.spinner();
                        ui.label("正在下载并校验更新包…");
                    }
                    UpdateView::Ready(_) => {
                        ui.label("更新包已验证。安装时会短暂断开共享。");
                        install = ui.add(action("安装并重启")).clicked();
                    }
                    UpdateView::Failed(error) => {
                        ui.label(error);
                        if ui.button("重试").clicked() {
                            self.updater = UpdateView::Checking(in_background(ctx, update::check));
                        }
                    }
                }
            });
        if install
            && let UpdateView::Ready(prepared) =
                std::mem::replace(&mut self.updater, UpdateView::Idle)
        {
            match prepared.start() {
                Ok(pipe) => {
                    self.update_exit = Some(pipe);
                    ctx.data_mut(|data| data.insert_temp(egui::Id::new(QUIT_FROM_TRAY), true));
                    ctx.send_viewport_cmd(View::Close);
                    ctx.request_repaint();
                }
                Err(e) => self.updater = UpdateView::Failed(format!("{e:#}")),
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn refresh_input_permissions(&mut self, s: &mut State) {
        if self
            .permission_request
            .as_ref()
            .is_some_and(|task| !matches!(task.try_recv(), Err(mpsc::TryRecvError::Empty)))
        {
            self.permission_request = None;
        }
        if !s.cfg.input {
            self.input_permissions = None;
            return;
        }
        if self.input_permissions.is_some_and(|(role, _, time)| {
            role == s.cfg.client && time.elapsed() < Duration::from_secs(1)
        }) {
            return;
        }
        let missing = permissions::missing(s.cfg.client);
        self.input_permissions = Some((s.cfg.client, missing, Instant::now()));
        // A receiver negotiates without input while untrusted. Renew the connection after approval.
        if !missing.any() && s.input_permission_blocked && s.active && !s.cfg.client {
            s.change(true);
        }
    }

    fn request_input_permissions(&mut self, ctx: &egui::Context, s: &State) -> bool {
        #[cfg(target_os = "macos")]
        {
            let controller = s.cfg.client;
            let missing = permissions::missing(controller);
            self.input_permissions = Some((controller, missing, Instant::now()));
            if missing.any() && self.permission_request.is_none() {
                self.permission_request = Some(in_background(ctx, move || {
                    permissions::request(controller);
                    Ok(())
                }));
            }
            !missing.any() && !s.input_permission_blocked
        }
        #[cfg(windows)]
        {
            let _ = (ctx, s);
            true
        }
    }

    #[cfg(target_os = "macos")]
    fn input_permission_controls(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, s: &mut State) {
        if !s.cfg.input {
            return;
        }
        let Some((_, missing, _)) = self.input_permissions else {
            return;
        };
        if !missing.any() && !s.input_permission_blocked {
            return;
        }
        ui.separator();
        ui.label(if missing.any() {
            "macOS 尚未授权键鼠共享。"
        } else {
            "系统设置已开启，请退出并重新打开 MacWin 以应用授权。"
        });
        ui.horizontal_wrapped(|ui| {
            if missing.any() && ui.button("请求权限").clicked() {
                self.request_input_permissions(ctx, s);
            }
            for (label, destination) in [
                ("打开输入监控", Settings::InputMonitoring),
                ("打开辅助功能", Settings::Accessibility),
            ] {
                if ui.button(label).clicked()
                    && let Err(error) = destination.open()
                {
                    s.error = format!("打开系统设置失败 {error:#}");
                }
            }
        });
    }

    fn content(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, s: &mut State) {
        ui.spacing_mut().item_spacing = egui::vec2(10., 9.);
        ui.spacing_mut().button_padding = egui::vec2(12., 6.);
        ui.horizontal(|ui| {
            ui.label(RichText::new("MacWin").strong().size(25.).color(INK));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let pending = s.input_pending;
                #[cfg(target_os = "macos")]
                let pending = pending || (s.cfg.input && s.input_permission_blocked);
                let ready = s.online && !pending;
                let fill = if ready {
                    Color32::from_rgb(232, 245, 236)
                } else {
                    Color32::from_rgb(234, 234, 238)
                };
                egui::Frame::new()
                    .fill(fill)
                    .corner_radius(16)
                    .inner_margin(egui::Margin::symmetric(9, 4))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(if ready {
                                "●  已连接"
                            } else if s.online {
                                "○  键鼠未就绪"
                            } else {
                                "○  未连接"
                            })
                            .small()
                            .color(if ready { GREEN } else { MUTED }),
                        );
                    });
            });
        });
        ui.add_space(4.);
        if let Some((code, reply)) = s.prompt.clone() {
            card(ui, |ui| {
                ui.strong("首次配对");
                ui.label(&s.status);
                ui.label(RichText::new(code).size(26.).monospace().color(BLUE));
                ui.label("请核对两台电脑显示的验证码。确认后将允许所选的键鼠控制和数据共享。");
                ui.horizontal(|ui| {
                    for (yes, title) in [(true, "一致，允许配对"), (false, "拒绝")] {
                        if ui.button(title).clicked() {
                            let _ = reply.send(yes);
                            s.prompt = None;
                            s.status = "等待对方确认".into();
                        }
                    }
                });
            });
            return;
        }
        let paired = s.cfg.peer.is_some();
        let before = (s.cfg.client, s.cfg.flags(), s.cfg.right, s.cfg.mapping);
        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.strong("设备与屏幕布局");
                ui.add_enabled_ui(!paired, |ui| {
                    ui.selectable_value(&mut s.cfg.client, false, "被控端");
                    ui.selectable_value(&mut s.cfg.client, true, "主控端");
                });
            });
            if self.forget {
                ui.label("确定移除这台设备？再次连接需在两端重新配对。");
                ui.horizontal(|ui| {
                    if ui.button("确认移除").clicked() {
                        self.forget = false;
                        s.cfg.peer = None;
                        s.ip.clear();
                        s.change(false);
                    }
                    if ui.button("取消").clicked() {
                        self.forget = false;
                    }
                });
                return;
            }
            if paired {
                ui.add_space(3.);
                topology(ui, s);
                if !s.active && s.cfg.client {
                    ui.horizontal(|ui| {
                        ui.label("对方 IPv4");
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut s.ip)
                                    .desired_width(200.)
                                    .char_limit(15),
                            )
                            .changed()
                        {
                            s.error.clear();
                        }
                    });
                }
            } else {
                device(
                    ui,
                    "本机",
                    if s.local.is_empty() {
                        "正在获取地址"
                    } else {
                        &s.local
                    },
                    true,
                );
                if s.devices.is_empty() {
                    ui.weak("正在查找附近设备…");
                }
                egui::ScrollArea::vertical()
                    .id_salt("peers")
                    .max_height(78.)
                    .show(ui, |ui| {
                        let mut pick = None;
                        for d in &s.devices {
                            if ui
                                .selectable_label(
                                    s.ip == d.ip.to_string(),
                                    format!("{}     {}", d.name, d.ip),
                                )
                                .clicked()
                            {
                                pick = Some(d.ip);
                            }
                        }
                        if let Some(ip) = pick {
                            s.ip = ip.to_string();
                            s.cfg.client = true;
                        }
                    });
                ui.horizontal(|ui| {
                    ui.label("对方 IP");
                    if ui
                        .add(
                            egui::TextEdit::singleline(&mut s.ip)
                                .hint_text("也可手动输入 IPv4")
                                .desired_width(240.)
                                .char_limit(15),
                        )
                        .changed()
                    {
                        s.cfg.client = true;
                    }
                });
            }
            if paired || (s.cfg.client && s.cfg.input) {
                ui.horizontal(|ui| {
                    if s.cfg.client && s.cfg.input {
                        ui.label(RichText::new("对方位置").small().color(MUTED));
                        ui.selectable_value(&mut s.cfg.right, false, "左");
                        ui.selectable_value(&mut s.cfg.right, true, "右");
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if paired && ui.small_button("解除配对").clicked() {
                            self.forget = true;
                        }
                    });
                });
            }
        });
        card(ui, |ui| {
            ui.strong("共享与启动");
            ui.horizontal(|ui| {
                if ui.checkbox(&mut s.cfg.input, "键鼠").changed() && s.cfg.input {
                    self.request_input_permissions(ctx, s);
                }
                ui.checkbox(&mut s.cfg.clip, "文字和截图");
                ui.checkbox(&mut s.cfg.files, "文件和文件夹");
            });
            ui.horizontal(|ui| {
                if ui.checkbox(&mut s.cfg.auto, "配对后自动连接").changed() {
                    s.save()
                }
                if ui
                    .checkbox(
                        &mut self.boot,
                        if cfg!(windows) {
                            "登录后自启"
                        } else {
                            "开机自启"
                        },
                    )
                    .changed()
                {
                    let result = if self.boot {
                        self.launcher.enable()
                    } else {
                        self.launcher.disable()
                    };
                    if let Err(e) = result {
                        self.boot = !self.boot;
                        s.error = format!("自启设置失败 {e}");
                    }
                }
            });
            #[cfg(target_os = "macos")]
            if s.cfg.client && s.cfg.input {
                use crate::pair::{CommandMode, SideButtons};
                ui.collapsing("按键映射 · Mac 控制 Windows", |ui| {
                    ui.label("Command 键（含鼠标模拟的快捷键）");
                    ui.horizontal_wrapped(|ui| {
                        let mode = &mut s.cfg.mapping.command;
                        ui.selectable_value(mode, CommandMode::CopyPaste, "仅复制粘贴转 Ctrl");
                        ui.selectable_value(mode, CommandMode::Windows, "全部转 Win");
                        ui.selectable_value(mode, CommandMode::Control, "全部转 Ctrl");
                    });
                    ui.label("鼠标侧键 4 / 5（已绑定快捷键时保持关闭）");
                    ui.horizontal_wrapped(|ui| {
                        let mode = &mut s.cfg.mapping.buttons;
                        ui.selectable_value(mode, SideButtons::Ignore, "关闭");
                        ui.selectable_value(mode, SideButtons::CopyPaste, "复制 / 粘贴");
                        ui.selectable_value(mode, SideButtons::PasteCopy, "粘贴 / 复制");
                    });
                    ui.small("修改后会重新连接，请避开文件传输。");
                });
            }
            #[cfg(target_os = "macos")]
            self.input_permission_controls(ctx, ui, s);
        });
        if before != (s.cfg.client, s.cfg.flags(), s.cfg.right, s.cfg.mapping) {
            let active = s.cfg.flags() != 0 && if paired { s.active } else { !s.cfg.client };
            s.change(active);
        }
        if s.cfg.flags() == 0 {
            ui.colored_label(BLUE, "请至少选择一个共享项");
        }
        ui.horizontal(|ui| {
            let label = match (s.active, s.cfg.client, paired, s.online) {
                (true, _, _, true) => "断开连接",
                (true, false, _, _) => "停止等待",
                (true, true, _, _) => "取消连接",
                (false, false, _, _) => "等待连接",
                (false, true, false, _) => "发起配对",
                _ => "连接",
            };
            if ui
                .add_enabled(s.active || s.cfg.flags() != 0, action(label))
                .clicked()
            {
                if !s.active && s.cfg.client && !s.ip.trim().parse().is_ok_and(network::lan) {
                    s.error = "请选择设备或填写局域网 IPv4".into();
                } else {
                    let active = !s.active;
                    s.change(active)
                }
            }
            let sharing = s.status.starts_with("共享中");
            if !sharing {
                ui.label(RichText::new(&s.status).small().color(MUTED));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.tray.is_some() && ui.small_button("收起到托盘").clicked() {
                    ctx.send_viewport_cmd(View::Visible(false));
                }
            });
        });
        if !s.error.is_empty() {
            ui.colored_label(Color32::DARK_RED, &s.error);
        }
    }
}

#[cfg(all(test, windows))]
#[test]
fn second_launch_requests_window_then_allows_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (owner, signal) = claim_window(dir.path()).unwrap().unwrap();
    assert!(claim_window(dir.path()).unwrap().is_none());
    assert!(claim_window(dir.path()).unwrap().is_none());
    assert!(signal.is_dir());
    std::fs::remove_dir(signal).unwrap();
    drop(owner);
    assert!(claim_window(dir.path()).unwrap().is_some());
}
