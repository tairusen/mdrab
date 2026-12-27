//! The window: one centred column in a fixed portrait rectangle. Plain
//! controls, no tray icon, nothing left running when it closes.

use eframe::egui;
use std::fmt::Write as _;
use std::io;
use std::sync::mpsc;
use std::thread;
use std::time::Instant;

use egui::{Color32, ComboBox, DragValue, RichText, Slider, TextEdit, Ui, ViewportBuilder};

use crate::audio::{self, Device};
use crate::discovery;
use crate::engine::{self, Engine, ReceiveConfig, SendConfig};
use crate::settings::Settings;

const WARN: Color32 = Color32::from_rgb(0xd4, 0xa0, 0x17);
const BAD: Color32 = Color32::from_rgb(0xd0, 0x40, 0x40);
const GOOD: Color32 = Color32::from_rgb(0x40, 0xa0, 0x50);
/// The picker's entry for the microphone mdrab itself provides, on Linux.
const OWN_MIC: &str = "\"mdrab\" (virtual microphone)";
/// Width of the one column everything stacks in.
const COLUMN: f32 = 400.0;

pub fn run(settings: Settings, note: Option<String>) -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            // A portrait rectangle, and it stays that shape.
            .with_inner_size([460.0, 740.0])
            .with_resizable(false),
        centered: true,
        ..Default::default()
    };
    eframe::run_native(
        "mdrab",
        options,
        Box::new(move |cc| {
            // A touch larger than the default, for comfortable reading.
            cc.egui_ctx.all_styles_mut(|style| {
                for font in style.text_styles.values_mut() {
                    font.size = (font.size * 1.15).round();
                }
            });
            Ok(Box::new(App::new(settings, note)))
        }),
    )
}

/// The Nearby computers search and what it has found so far.
enum Scan {
    Idle,
    Running(mpsc::Receiver<io::Result<Vec<discovery::Instance>>>),
    Found(Vec<discovery::Instance>),
    Failed(String),
}

struct App {
    settings: Settings,
    /// What is on disk. Settings are saved whenever they differ from this.
    saved: Settings,
    note: Option<String>,
    devices: Vec<Device>,
    devices_error: Option<String>,
    engine: Option<Engine>,
    error: Option<String>,
    /// When packets last arrived, for the "receiving" light.
    last_packet: Option<Instant>,
    packets_seen: u64,
    /// Answers scans while the window is open.
    responder: discovery::Responder,
    scan: Scan,
}

impl App {
    fn new(settings: Settings, note: Option<String>) -> Self {
        let mut app = Self {
            saved: settings.clone(),
            settings,
            note,
            devices: Vec::new(),
            devices_error: None,
            engine: None,
            error: None,
            last_packet: None,
            packets_seen: 0,
            responder: discovery::Responder::start(),
            scan: Scan::Idle,
        };
        app.refresh_devices();
        app
    }

    fn refresh_devices(&mut self) {
        match audio::list_devices() {
            Ok(devices) => {
                self.devices_error = devices.is_empty().then(|| "no audio devices found".into());
                self.devices = devices;
            }
            Err(e) => {
                self.devices_error = Some(format!("can't list audio devices: {e}"));
                self.devices.clear();
            }
        }
    }

    fn start(&mut self) {
        self.error = None;
        let s = &self.settings;
        let send = s.send.then(|| SendConfig { device: s.send_device.clone(), host: s.host.trim().to_string(), port: s.port });
        let receive = s.receive.then(|| ReceiveConfig { device: s.receive_device.clone(), port: s.port, buffer_ms: s.buffer_ms });
        let missing = if send.is_none() && receive.is_none() {
            Some("Tick at least one of the two options.")
        } else if send.as_ref().is_some_and(|c| c.device.is_empty()) {
            Some("Pick a device to send from.")
        } else if send.as_ref().is_some_and(|c| c.host.is_empty()) {
            Some("Enter the other computer's address.")
        } else if receive.as_ref().is_some_and(|c| c.device.is_empty() && !cfg!(target_os = "linux")) {
            Some("Pick where received audio should go.")
        } else {
            None
        };
        if let Some(message) = missing {
            self.error = Some(message.into());
            return;
        }
        // Capturing needs the system's blessing; ask for it before touching
        // a device, so the message can say what to do.
        if send.is_some() {
            match audio::capture_permission() {
                audio::CapturePermission::Granted => {}
                audio::CapturePermission::Undetermined => {
                    audio::request_capture_permission();
                    self.error = Some(
                        "The system is asking whether mdrab may use audio input. Answer the prompt, then press Start again.".into(),
                    );
                    return;
                }
                audio::CapturePermission::Blocked => {
                    self.error = Some(
                        "The system is blocking audio input for mdrab. Allow it in the privacy settings (on macOS: System Settings, Privacy & Security, Microphone), then press Start again.".into(),
                    );
                    return;
                }
            }
        }
        match Engine::start(send.as_ref(), receive.as_ref()) {
            Ok(engine) => {
                self.engine = Some(engine);
                self.last_packet = None;
                self.packets_seen = 0;
            }
            Err(message) => self.error = Some(message),
        }
    }

    fn stop(&mut self) {
        self.engine = None;
    }

    fn start_scan(&mut self) {
        let (sent, received) = mpsc::channel();
        thread::spawn(move || {
            let _ = sent.send(discovery::scan());
        });
        self.scan = Scan::Running(received);
    }

    fn page(&mut self, ui: &mut Ui) {
        // One fixed-width column, centred in the window; everything stacks
        // in it.
        let window = ui.max_rect();
        let left = window.left() + ((window.width() - COLUMN) / 2.0).max(0.0);
        let rect =
            egui::Rect::from_min_size(egui::pos2(left, window.top() + 10.0), egui::vec2(COLUMN, window.height() - 20.0));
        let mut column = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::top_down(egui::Align::Center)),
        );
        self.body(&mut column);
        ui.advance_cursor_after_rect(column.min_rect());
    }

    fn body(&mut self, ui: &mut Ui) {
        let running = self.engine.is_some();
        ui.heading("mdrab");
        ui.label(RichText::new("multi-device remote audio bridge").weak());
        if let Some(note) = &self.note {
            ui.colored_label(WARN, note);
        }

        ui.add_space(10.0);
        self.send_section(ui, running);
        ui.add_space(6.0);
        self.receive_section(ui, running);
        ui.add_space(6.0);
        self.nearby_section(ui);

        ui.add_space(12.0);
        ui.horizontal(|ui| {
            ui.add_enabled_ui(!running, |ui| {
                if ui.button("Start").clicked() {
                    self.start();
                }
            });
            ui.add_enabled_ui(running, |ui| {
                if ui.button("Stop").clicked() {
                    self.stop();
                }
            });
            if ui.button("Refresh devices").clicked() {
                self.refresh_devices();
            }
        });
        if let Some(error) = &self.error {
            ui.colored_label(BAD, error);
        }

        ui.add_space(4.0);
        self.status(ui);
        self.save();
        // Keep the handshake answer current: what this window is set to do,
        // and where it streams.
        self.responder.set(self.settings.port, self.settings.send, self.settings.receive);
    }

    fn send_section(&mut self, ui: &mut Ui, running: bool) {
        ui.group(|ui| {
            ui.set_width(ui.available_width());
            ui.add_enabled_ui(!running, |ui| {
                ui.checkbox(&mut self.settings.send, "Send audio from this computer");
            });
            ui.add_enabled_ui(!running && self.settings.send, |ui| {
                egui::Grid::new("send").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                    ui.label("Device");
                    device_picker(&self.devices, ui, &mut self.settings.send_device, true);
                    ui.end_row();
                    ui.label("To");
                    ui.horizontal(|ui| {
                        ui.add(TextEdit::singleline(&mut self.settings.host).desired_width(200.0).hint_text("other computer's address"));
                        ui.label(":");
                        ui.add(DragValue::new(&mut self.settings.port).range(1..=65535));
                    });
                    ui.end_row();
                });
                ui.label(
                    RichText::new("To send another program's output, pick the device it plays to: BlackHole 2ch on macOS, or your speakers on Linux.")
                        .weak()
                        .small(),
                );
            });
        });
    }

    fn receive_section(&mut self, ui: &mut Ui, running: bool) {
        ui.group(|ui| {
            ui.set_width(ui.available_width());
            ui.add_enabled_ui(!running, |ui| {
                ui.checkbox(&mut self.settings.receive, "Receive audio as a microphone on this computer");
            });
            ui.add_enabled_ui(self.settings.receive, |ui| {
                egui::Grid::new("receive").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                    ui.add_enabled_ui(!running, |ui| {
                        ui.label("Output");
                        device_picker(&self.devices, ui, &mut self.settings.receive_device, false);
                        ui.end_row();
                    });
                    // One setting, shown in both sections: a computer sends
                    // to and receives on the same port.
                    ui.add_enabled_ui(!running, |ui| {
                        ui.label("Port");
                        ui.add(DragValue::new(&mut self.settings.port).range(1..=65535));
                        ui.end_row();
                    });
                    // The one setting that can change while running.
                    ui.label("Buffer");
                    let before = self.settings.buffer_ms;
                    ui.add(Slider::new(&mut self.settings.buffer_ms, 1..=200).suffix(" ms"));
                    if before != self.settings.buffer_ms && let Some(engine) = &self.engine {
                        engine.set_buffer_ms(self.settings.buffer_ms);
                    }
                    ui.end_row();
                });
                ui.label(
                    RichText::new("Cable: 5–10 ms. Wi-Fi: 20–30 ms. More is safer against dropouts, but adds delay.")
                        .weak()
                        .small(),
                );
            });
        });
    }

    fn nearby_section(&mut self, ui: &mut Ui) {
        ui.group(|ui| {
            ui.set_width(ui.available_width());
            ui.heading("Nearby computers");
            ui.add_space(2.0);

            // A scan running from an earlier frame may have finished.
            let mut next = None;
            if let Scan::Running(received) = &mut self.scan {
                match received.try_recv() {
                    Ok(Ok(found)) => next = Some(Scan::Found(found)),
                    Ok(Err(e)) => next = Some(Scan::Failed(e.to_string())),
                    Err(mpsc::TryRecvError::Disconnected) => {
                        next = Some(Scan::Failed("the scan stopped unexpectedly".into()));
                    }
                    Err(mpsc::TryRecvError::Empty) => {}
                }
            }
            if let Some(scan) = next {
                self.scan = scan;
            }

            ui.horizontal(|ui| {
                let scanning = matches!(self.scan, Scan::Running(_));
                ui.add_enabled_ui(!scanning, |ui| {
                    if ui.button("Scan").clicked() {
                        self.start_scan();
                    }
                });
                match &self.scan {
                    Scan::Idle => ui.label(RichText::new("Find other computers running mdrab.").weak().small()),
                    Scan::Running(_) => ui.label(RichText::new("scanning…").weak()),
                    Scan::Found(found) if found.is_empty() => {
                        ui.label(RichText::new("nothing found").weak())
                    }
                    Scan::Found(_) => ui.label(RichText::new("Click one to fill in To and Port.").weak().small()),
                    Scan::Failed(message) => ui.label(RichText::new(format!("scan failed: {message}")).color(WARN).small()),
                };
            });
            // The list, and what a click on a row fills in.
            let mut chosen = None;
            if let Scan::Found(found) = &self.scan {
                for instance in found {
                    let label =
                        format!("{} · {}:{} · {}", instance.name, instance.addr, instance.stream_port, instance.role_text());
                    if ui.selectable_label(false, &label).clicked() {
                        chosen = Some(instance.clone());
                    }
                }
            }
            if let Some(instance) = chosen {
                self.settings.host = instance.address_text();
                self.settings.port = instance.stream_port;
            }
            ui.label(
                RichText::new("Both windows have to be open, and firewalls have to allow UDP 5005.")
                    .weak()
                    .small(),
            );
        });
    }

    fn status(&mut self, ui: &mut Ui) {
        let Some(engine) = &self.engine else {
            return;
        };
        engine.decay_peak();
        let view = engine.view();
        ui.separator();
        if let Some(s) = view.send {
            let live = s.idle_ms.is_some_and(|ms| ms < 500);
            ui.horizontal(|ui| {
                light(ui, live);
                let mut text = format!("Sending · {} packets of {} frames", s.packets_sent, s.packet_frames);
                if s.block_frames > 0 {
                    let _ = write!(text, " · device block {} ({})", s.block_frames, frames_as_ms(s.block_frames));
                }
                ui.label(text);
                meter(ui, s.peak);
            });
            let mut problems = Vec::new();
            if s.queue_drops > 0 {
                problems.push(format!("{} dropped (the sender thread fell behind)", s.queue_drops));
            }
            if s.send_errors > 0 {
                problems.push(format!("{} send errors (network problem?)", s.send_errors));
            }
            if !problems.is_empty() {
                ui.colored_label(WARN, problems.join(" · "));
            }
        }
        if let Some((st, source, errors)) = view.receive {
            if st.packets_rx != self.packets_seen {
                self.packets_seen = st.packets_rx;
                self.last_packet = Some(Instant::now());
            }
            let live = self.last_packet.is_some_and(|t| t.elapsed().as_millis() < 500);
            ui.horizontal(|ui| {
                light(ui, live);
                ui.label(format!(
                    "Receiving · from {}",
                    source.map_or_else(|| "nothing yet".into(), |a| a.to_string())
                ));
            });
            let mut text = format!(
                "{} packets · Buffer {} ms · drift {} ppm · lost {} · underruns {}",
                st.packets_rx,
                engine::ms_of(st.level),
                st.rate_error_ppm,
                st.lost,
                st.underruns
            );
            if st.block_frames > 0 {
                let _ = write!(text, " · device block {} ({})", st.block_frames, frames_as_ms(st.block_frames));
            }
            ui.label(text);
            if errors > 0 {
                ui.colored_label(WARN, format!("{errors} socket errors"));
            }
        }
    }

    fn save(&mut self) {
        if self.settings != self.saved {
            match self.settings.save() {
                Ok(()) => self.saved = self.settings.clone(),
                Err(e) => self.error = Some(e),
            }
        }
    }
}

/// Lists devices that have the kind of stream asked for.
fn device_picker(devices: &[Device], ui: &mut Ui, selected: &mut String, inputs: bool) {
    let fits = |d: &Device| if inputs { d.inputs > 0 } else { d.outputs > 0 };
    let candidates: Vec<&Device> = devices.iter().filter(|d| fits(d)).collect();
    let shown = if selected.is_empty() && cfg!(target_os = "linux") && !inputs {
        OWN_MIC.to_string()
    } else {
        candidates
            .iter()
            .find(|d| d.id == *selected)
            .map_or_else(|| "(pick a device)".into(), |d| d.name.clone())
    };
    ComboBox::from_id_salt(if inputs { "send-device" } else { "receive-device" })
        .selected_text(shown)
        .show_ui(ui, |ui| {
            if cfg!(target_os = "linux") && !inputs {
                ui.selectable_value(selected, String::new(), OWN_MIC);
            }
            for device in &candidates {
                ui.selectable_value(selected, device.id.clone(), &device.name);
            }
        });
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.page(ui);
        // The counters change when packets flow, not when the mouse moves;
        // without a repaint request they'd sit frozen between movements,
        // which looks exactly like the program having stopped.
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
    }
}

/// A device block length as a duration, e.g. "2.7 ms".
fn frames_as_ms(frames: u32) -> String {
    let tenths = (u64::from(frames) * 10_000 + u64::from(crate::rtp::RATE / 2)) / u64::from(crate::rtp::RATE);
    format!("{}.{} ms", tenths / 10, tenths % 10)
}

fn light(ui: &mut Ui, on: bool) {
    ui.label(RichText::new("●").color(if on { GOOD } else { Color32::GRAY }));
}

fn meter(ui: &mut Ui, level: f32) {
    let level = level.clamp(0.0, 1.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(90.0, 12.0), egui::Sense::hover());
    let fill = rect.with_max_x(rect.left() + rect.width() * level);
    ui.painter().rect_filled(rect, 2.0, Color32::from_black_alpha(60));
    ui.painter().rect_filled(fill, 2.0, if level > 0.9 { BAD } else { GOOD });
}
