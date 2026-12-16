use crate::{
    network::{self, Shared, State},
    pair::Config,
};
use anyhow::{Context, Result};
use eframe::egui::{self, Color32, RichText, ViewportCommand as View};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tray_icon::{
    TrayIcon, TrayIconBuilder,
    menu::{Menu, MenuEvent, MenuItem},
};

const TEAL: Color32 = Color32::from_rgb(8, 111, 105);
const INK: Color32 = Color32::from_rgb(24, 43, 59);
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
fn icon() -> Vec<u8> {
    let mut data = vec![];
    for y in 0..32 {
        for x in 0..32 {
            let pixel = if (7..25).contains(&y) && ((3..14).contains(&x) || (18..29).contains(&x)) {
                if x == 3 || x == 13 || x == 18 || x == 28 || y == 7 || y == 24 {
                    [255, 255, 255, 255]
                } else {
                    [8, 111, 105, 255]
                }
            } else if (x - 16i32).pow(2) + (y - 16i32).pow(2) < 240 {
                [8, 111, 105, 255]
            } else {
                [0; 4]
            };
            data.extend(pixel);
        }
    }
    data
}
pub fn show(ctx: &egui::Context) {
    ctx.send_viewport_cmd(View::Visible(true));
    ctx.send_viewport_cmd(View::Minimized(false));
    ctx.send_viewport_cmd(View::Focus);
    ctx.request_repaint();
}
fn tray(ctx: egui::Context) -> Result<TrayIcon> {
    let menu = Menu::new();
    menu.append(&MenuItem::with_id("show", "打开 MacWin", true, None))?;
    menu.append(&MenuItem::with_id("exit", "退出并停止共享", true, None))?;
    MenuEvent::set_event_handler(Some(move |evt: MenuEvent| {
        if evt.id.as_ref() == "show" {
            show(&ctx)
        } else if evt.id.as_ref() == "exit" {
            ctx.send_viewport_cmd(View::Close);
            ctx.request_repaint();
        }
    }));
    Ok(TrayIconBuilder::new()
        .with_tooltip("MacWin")
        .with_menu(Box::new(menu))
        .with_icon(tray_icon::Icon::from_rgba(icon(), 32, 32)?)
        .build()?)
}
pub fn open() -> Result<()> {
    let path = directories::ProjectDirs::from("dev", "MacWin", "MacWin")
        .context("配置目录不可用")?
        .config_dir()
        .join("device.json");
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
        active,
        ip,
        generation: 0,
        prompt: None,
        error: String::new(),
    }));
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("MacWin")
            .with_inner_size([470., 454.])
            .with_min_inner_size([450., 420.])
            .with_icon(egui::IconData {
                rgba: icon(),
                width: 32,
                height: 32,
            }),
        ..Default::default()
    };
    eframe::run_native(
        "MacWin",
        options,
        Box::new(move |cc| {
            let ctx = &cc.egui_ctx;
            fonts(ctx);
            let mut v = egui::Visuals::light();
            v.panel_fill = Color32::from_rgb(244, 247, 248);
            v.override_text_color = Some(INK);
            v.selection.bg_fill = Color32::from_rgb(176, 229, 219);
            v.selection.stroke.color = TEAL;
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
            network::start(state.clone(), ctx.clone());
            Ok(Box::new(App {
                state,
                launcher,
                boot,
                tray,
                forget: false,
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
}
fn card(ui: &mut egui::Ui, content: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(Color32::WHITE)
        .corner_radius(12)
        .inner_margin(16)
        .stroke(egui::Stroke::new(1.0f32, Color32::from_rgb(223, 231, 234)))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            content(ui);
        });
}
fn action(text: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(text).color(Color32::WHITE).strong())
        .fill(TEAL)
        .min_size(egui::vec2(110., 34.))
}
impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        ctx.request_repaint_after(Duration::from_millis(650));
        let shared = self.state.clone();
        let mut s = shared.lock().unwrap();
        let frame = egui::Frame::central_panel(&ctx.style()).inner_margin(20);
        egui::CentralPanel::default().frame(frame).show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                self.content(ctx, ui, &mut s);
            });
        });
    }
}
impl App {
    fn content(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, s: &mut State) {
        ui.spacing_mut().item_spacing = egui::vec2(10., 9.);
        ui.spacing_mut().button_padding = egui::vec2(12., 6.);
        ui.horizontal(|ui| {
            ui.label(RichText::new("MacWin").strong().size(25.).color(INK));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.tray.is_some() && ui.small_button("收起到托盘").clicked() {
                    ctx.send_viewport_cmd(View::Visible(false))
                }
                ui.colored_label(
                    if s.online { TEAL } else { Color32::GRAY },
                    if s.online {
                        "● 已连接"
                    } else {
                        "○ 未连接"
                    },
                );
            });
        });
        ui.weak(format!(
            "本机 IPv4    {}",
            if s.local.is_empty() {
                "查找中…"
            } else {
                &s.local
            }
        ));
        if let Some((code, reply)) = s.prompt.clone() {
            card(ui, |ui| {
                ui.strong("首次配对");
                ui.label(&s.status);
                ui.label(RichText::new(code).size(26.).monospace().color(TEAL));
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
        let before = (s.cfg.client, s.cfg.flags(), s.cfg.right);
        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.strong("本机角色");
                ui.add_enabled_ui(!paired, |ui| {
                    ui.selectable_value(&mut s.cfg.client, false, "被控端");
                    ui.selectable_value(&mut s.cfg.client, true, "主控端");
                });
                if paired && ui.small_button("解除配对").clicked() {
                    self.forget = true;
                }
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
                ui.horizontal(|ui| {
                    ui.label("对方 IP");
                    if !s.active && s.cfg.client {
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
                    } else {
                        ui.label(&s.ip);
                    }
                });
            } else {
                ui.weak("在连接键鼠的电脑选择对方，另一台保持被控端。");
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
            if s.cfg.client && s.cfg.input {
                ui.horizontal(|ui| {
                    ui.label("对方位置");
                    ui.selectable_value(&mut s.cfg.right, false, "左侧");
                    ui.selectable_value(&mut s.cfg.right, true, "右侧");
                });
            }
        });
        card(ui, |ui| {
            ui.strong("共享与启动");
            ui.horizontal(|ui| {
                ui.checkbox(&mut s.cfg.input, "键鼠");
                ui.checkbox(&mut s.cfg.clip, "文字和截图");
                ui.checkbox(&mut s.cfg.files, "文件和文件夹");
            });
            ui.horizontal(|ui| {
                if ui.checkbox(&mut s.cfg.auto, "配对后自动连接").changed() {
                    s.save()
                }
                if ui.checkbox(&mut self.boot, "开机自启").changed() {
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
        });
        if before != (s.cfg.client, s.cfg.flags(), s.cfg.right) {
            let active = s.cfg.flags() != 0 && if paired { s.active } else { !s.cfg.client };
            s.change(active);
        }
        if s.cfg.flags() == 0 {
            ui.colored_label(TEAL, "请至少选择一个共享项");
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
            ui.label(&s.status);
        });
        if !s.error.is_empty() {
            ui.colored_label(Color32::DARK_RED, &s.error);
        }
        ui.weak("复制即发送，包含隐藏文件和敏感文字。仅连接可信设备。");
    }
}
