#![windows_subsystem = "windows"]

mod disk;

use std::io::ErrorKind;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};

use disk::{Attribute, Disk, Health, Smart};
use eframe::egui::text::{LayoutJob, TextWrapping};
use eframe::egui::{
    self, Align, Align2, Color32, FontFamily, FontId, Layout, Response, RichText, Role, Sense,
    Shape, Stroke, StrokeKind, TextStyle, Theme, Vec2, WidgetInfo, pos2, vec2,
};
use egui_extras::{Column, TableBuilder};

/// Glyphs of the icon font that comes with Windows.
mod glyph {
    pub const REFRESH: &str = "\u{E72C}";
    pub const DRIVE: &str = "\u{EDA2}";
    pub const USB: &str = "\u{E88E}";
    pub const TEMPERATURE: &str = "\u{E9CA}";
    pub const HOURS: &str = "\u{E823}";
    pub const POWER: &str = "\u{E7E8}";
    pub const READS: &str = "\u{E896}";
    pub const WRITES: &str = "\u{E898}";
    pub const SERIAL: &str = "\u{E8EC}";
    pub const FIRMWARE: &str = "\u{E950}";
    pub const ROTATION: &str = "\u{E7AD}";
    pub const ADMIN: &str = "\u{E7EF}";
}

fn main() -> eframe::Result {
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png"))
        .expect("the bundled icon is a valid PNG");
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_icon(icon)
            .with_inner_size([1060.0, 720.0])
            .with_min_inner_size([1000.0, 520.0]),
        ..Default::default()
    };
    eframe::run_native(
        "SSX DiskInfo",
        options,
        Box::new(|cc| {
            install_fonts(&cc.egui_ctx);
            install_theme(&cc.egui_ctx);
            let mut app = App { disks: Vec::new(), selected: 0, scan: None };
            app.refresh(&cc.egui_ctx);
            Ok(Box::new(app))
        }),
    )
}

// ---------------------------------------------------------------- Look

fn semibold() -> FontFamily {
    FontFamily::Name("semibold".into())
}

fn icons() -> FontFamily {
    FontFamily::Name("icons".into())
}

/// Uses the fonts installed with Windows. A missing file falls back to egui's own font.
fn install_fonts(ctx: &egui::Context) {
    let folder = std::env::var("SystemRoot").unwrap_or(r"C:\Windows".into()) + r"\Fonts\";
    let mut fonts = egui::FontDefinitions::default();
    let families: [(FontFamily, &[&str]); 3] = [
        (FontFamily::Proportional, &["segoeui.ttf"]),
        (semibold(), &["seguisb.ttf"]),
        (icons(), &["SegoeIcons.ttf", "segmdl2.ttf"]), // Windows 11, Windows 10
    ];
    for (family, files) in families {
        let fallback = fonts.families[&FontFamily::Proportional].clone();
        let names = fonts.families.entry(family).or_insert(fallback);
        let font = files.iter().find_map(|file| Some((file, std::fs::read(folder.clone() + file).ok()?)));
        if let Some((file, bytes)) = font {
            names.insert(0, file.to_string());
            fonts.font_data.insert(file.to_string(), Arc::new(egui::FontData::from_owned(bytes)));
        }
    }
    ctx.set_fonts(fonts);
}

/// Neutral greys only, so that the health colors are the one thing that stands out.
fn install_theme(ctx: &egui::Context) {
    let rgb = |hex: u32| Color32::from_rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8);
    #[rustfmt::skip]
    let themes = [
        //            background  sidebar   selected  text      muted     line
        (Theme::Dark,  [0x1E2228, 0x262B33, 0x323944, 0xE9ECF0, 0xA0AAB6, 0x363D48]),
        (Theme::Light, [0xFFFFFF, 0xF0F3F6, 0xDCE4EC, 0x1B2026, 0x525D6A, 0xDCE1E7]),
    ];
    for (theme, colors) in themes {
        let [background, sidebar, selected, text, muted, line] = colors.map(rgb);
        ctx.style_mut_of(theme, |style| {
            style.text_styles = [
                (TextStyle::Heading, FontId::new(24.0, semibold())),
                (TextStyle::Body, FontId::proportional(14.0)),
                (TextStyle::Button, FontId::proportional(14.0)),
                (TextStyle::Small, FontId::proportional(12.0)),
                (TextStyle::Monospace, FontId::monospace(13.0)),
            ]
            .into();
            style.spacing.icon_spacing = 8.0;
            let visuals = &mut style.visuals;
            visuals.panel_fill = background;
            visuals.faint_bg_color = sidebar;
            visuals.extreme_bg_color = selected;
            visuals.weak_text_color = Some(muted);
            visuals.widgets.noninteractive.fg_stroke.color = text;
            visuals.widgets.noninteractive.bg_stroke.color = line;
            visuals.widgets.inactive.fg_stroke.color = text;
            visuals.widgets.inactive.weak_bg_fill = selected;
        });
    }
}

fn health_color(ui: &egui::Ui, health: Health) -> Color32 {
    let (dark, light) = match health {
        Health::Good => ([0x5E, 0xA5, 0xFF], [0x1A, 0x5F, 0xBA]),
        Health::Caution => ([0xF5, 0xB8, 0x3D], [0x85, 0x54, 0x00]),
        Health::Bad => ([0xFF, 0x7B, 0x76], [0xB7, 0x1C, 0x1C]),
        Health::Unknown => ([0xA0, 0xAA, 0xB6], [0x52, 0x5D, 0x6A]),
    };
    let [r, g, b] = if ui.visuals().dark_mode { dark } else { light };
    Color32::from_rgb(r, g, b)
}

fn icon(glyph: &str, size: f32) -> RichText {
    RichText::new(glyph).family(icons()).size(size)
}

// ---------------------------------------------------------------- App

struct App {
    disks: Vec<Disk>,
    /// PhysicalDrive number, which stays valid when a refresh changes the list.
    selected: u32,
    scan: Option<Receiver<Vec<Disk>>>,
}

impl App {
    /// Scans on a thread: a sleeping hard disk can take seconds to answer.
    fn refresh(&mut self, ctx: &egui::Context) {
        let (sender, receiver) = channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            _ = sender.send(disk::scan());
            ctx.request_repaint();
        });
        self.scan = Some(receiver);
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        let scanning = self.scan.is_some();
        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
            let label = if scanning { "Reading drives…" } else { "Refresh (F5)" };
            let button = egui::Button::new((icon(glyph::REFRESH, 14.0), label))
                .min_size(vec2(ui.available_width(), 34.0))
                .corner_radius(6);
            let clicked = ui.add_enabled(!scanning, button).clicked();
            if clicked || (!scanning && ui.input(|input| input.key_pressed(egui::Key::F5))) {
                self.refresh(ui.ctx());
            }
            ui.add_space(8.0);
            ui.with_layout(Layout::top_down(Align::Min), |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 4.0;
                    for disk in &self.disks {
                        if drive_row(ui, disk, disk.number == self.selected).clicked() {
                            self.selected = disk.number;
                        }
                    }
                });
            });
        });
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if let Some(disks) = self.scan.as_ref().and_then(|scan| scan.try_recv().ok()) {
            self.scan = None;
            if !disks.iter().any(|disk| disk.number == self.selected) {
                self.selected = disks.first().map_or(0, |disk| disk.number);
            }
            self.disks = disks;
        }

        let sidebar = egui::Frame::new().fill(ui.visuals().faint_bg_color).inner_margin(12);
        egui::Panel::left("drives")
            .exact_size(250.0)
            .resizable(false)
            .show_separator_line(false)
            .frame(sidebar)
            .show(ui, |ui| self.sidebar(ui));

        let content = egui::Frame::new().fill(ui.visuals().panel_fill).inner_margin(24);
        egui::CentralPanel::default().frame(content).show(ui, |ui| {
            match self.disks.iter().find(|disk| disk.number == self.selected) {
                Some(disk) => disk_ui(ui, disk),
                None if self.scan.is_some() => _ = ui.weak("Reading drives…"),
                None => _ = ui.label("No drives found. Connect one, then refresh."),
            }
        });
    }
}

fn drive_row(ui: &mut egui::Ui, disk: &Disk, selected: bool) -> Response {
    let place = if disk.letters.is_empty() {
        format!("Disk {}", disk.number)
    } else {
        disk.letters.clone()
    };
    let (health, state, temperature) = match &disk.smart {
        Ok(smart) => (smart.health, format!("{:?}", smart.health), temperature_text(smart)),
        Err(error) if error.kind() == ErrorKind::Unsupported => {
            (Health::Unknown, "No S.M.A.R.T.".into(), String::new())
        }
        Err(_) => (Health::Unknown, "Unknown".into(), String::new()),
    };

    let (rect, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), 56.0), Sense::click());
    let (visuals, painter) = (ui.visuals(), ui.painter());
    let (text, muted) = (visuals.text_color(), visuals.weak_text_color());
    let color = health_color(ui, health);
    if selected {
        painter.rect_filled(rect, 6.0, visuals.extreme_bg_color);
    } else if response.hovered() {
        painter.rect_filled(rect, 6.0, visuals.extreme_bg_color.gamma_multiply(0.5));
    }
    if response.has_focus() {
        painter.rect_stroke(rect, 6.0, Stroke::new(2.0, text), StrokeKind::Inside);
    }

    let (top, bottom) = (rect.top() + 19.0, rect.top() + 38.0);
    let (left, right) = (rect.left() + 44.0, rect.right() - 12.0);
    let glyph = if disk.interface == "USB" { glyph::USB } else { glyph::DRIVE };
    let center = pos2(rect.left() + 23.0, rect.center().y);
    painter.text(center, Align2::CENTER_CENTER, glyph, FontId::new(20.0, icons()), color);
    painter.text(pos2(left, top), Align2::LEFT_CENTER, &place, FontId::new(14.0, semibold()), text);
    painter.text(pos2(right, top), Align2::RIGHT_CENTER, &temperature, FontId::proportional(14.0), text);
    let small = FontId::proportional(12.0);
    let state_rect =
        painter.text(pos2(right, bottom), Align2::RIGHT_CENTER, &state, small.clone(), color);
    let model = painter.layout_job(LayoutJob {
        wrap: TextWrapping::truncate_at_width(state_rect.left() - 8.0 - left),
        ..LayoutJob::simple_singleline(disk.model.clone(), small, muted)
    });
    painter.galley(pos2(left, bottom - model.size().y / 2.0), model, muted);

    response.widget_info(|| {
        let label = format!("{place} {} {state} {temperature}", disk.model);
        WidgetInfo::selected(Role::Button, true, selected, label)
    });
    response
}

fn disk_ui(ui: &mut egui::Ui, disk: &Disk) {
    let smart = disk.smart.as_ref().ok();
    ui.horizontal_top(|ui| {
        ring(ui, disk);
        ui.add_space(24.0);
        ui.vertical(|ui| {
            ui.heading(&disk.model);
            let place = if disk.letters.is_empty() { "no drive letter" } else { &disk.letters };
            ui.weak(format!("{}, {}, {place}", bytes_text(disk.size as u128), disk.interface));
            ui.add_space(10.0);
            if let Some((smart, temperature)) = smart.and_then(|s| Some((s, s.temperature?))) {
                temperature_bar(ui, temperature, smart.warning_temperature);
                ui.add_space(14.0);
            }
            facts(ui, disk);
        });
    });
    ui.add_space(20.0);

    match &disk.smart {
        Ok(smart) => attribute_table(ui, &smart.attributes),
        Err(error) if error.kind() == ErrorKind::PermissionDenied => {
            ui.label("Windows only lets administrators read S.M.A.R.T. data from this drive.");
            ui.add_space(8.0);
            let button = egui::Button::new((icon(glyph::ADMIN, 14.0), "Restart as administrator"))
                .min_size(vec2(0.0, 34.0))
                .corner_radius(6);
            if ui.add(button).clicked() && restart_as_admin() {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        Err(error) if error.kind() == ErrorKind::Unsupported => _ = ui.label(error.to_string()),
        Err(error) => _ = ui.label(format!("Could not read S.M.A.R.T. data: {error}")),
    }
}

/// A disk platter. Its lit sectors show the life left, or the used space of a drive without S.M.A.R.T. data.
fn ring(ui: &mut egui::Ui, disk: &Disk) {
    let (health, lit, title, detail) = match (&disk.smart, disk.space) {
        (Ok(smart), _) => {
            let health = smart.health;
            let lit = match smart.life_percent {
                Some(life) => lit_sectors(life.into(), 100),
                None if health == Health::Unknown => 0,
                None => SECTORS,
            };
            let life = smart.life_percent.map_or(String::new(), |life| format!("{life} % life left"));
            (health, lit, format!("{health:?}"), life)
        }
        // Grey like an unknown health, because space says nothing about it.
        (Err(_), Some((free, total))) => {
            let detail = format!("free of {}", bytes_text(total.into()));
            (Health::Unknown, lit_sectors(total - free, total), bytes_text(free.into()), detail)
        }
        (Err(_), None) => (Health::Unknown, 0, "Unknown".into(), String::new()),
    };

    let (rect, response) = ui.allocate_exact_size(Vec2::splat(176.0), Sense::hover());
    let (painter, center) = (ui.painter(), rect.center());
    let color = health_color(ui, health);
    let (outer, inner) = (rect.width() / 2.0, rect.width() / 2.0 - 18.0);
    let step = std::f32::consts::TAU / SECTORS as f32;
    for sector in 0..SECTORS {
        let start = sector as f32 * step - std::f32::consts::FRAC_PI_2;
        let point = |radius: f32, angle: f32| center + radius * Vec2::angled(angle);
        // The gap has the same width at both edges, like the spokes of a platter.
        let (gap_outer, gap_inner) = (1.25 / outer, 1.25 / inner);
        let corners = vec![
            point(outer, start + gap_outer),
            point(outer, start + step - gap_outer),
            point(inner, start + step - gap_inner),
            point(inner, start + gap_inner),
        ];
        let fill = if sector < lit { color } else { ui.visuals().extreme_bg_color };
        painter.add(Shape::convex_polygon(corners, fill, Stroke::NONE));
    }

    let raise = if detail.is_empty() { 0.0 } else { 10.0 };
    painter.text(center - vec2(0.0, raise), Align2::CENTER_CENTER, &title, FontId::new(26.0, semibold()), color);
    let muted = ui.visuals().weak_text_color();
    painter.text(center + vec2(0.0, 16.0), Align2::CENTER_CENTER, &detail, FontId::proportional(14.0), muted);
    response.widget_info(|| {
        let subject = if disk.smart.is_ok() { "Health" } else { "Space" };
        WidgetInfo::labeled(Role::Label, true, format!("{subject}: {title} {detail}"))
    });
}

const SECTORS: usize = 40;

/// Rounded up, so that a small part still shows.
fn lit_sectors(part: u64, whole: u64) -> usize {
    (part as u128 * SECTORS as u128).div_ceil(whole as u128) as usize
}

fn temperature_bar(ui: &mut egui::Ui, temperature: i32, warning: i32) {
    let health = if temperature >= warning { Health::Caution } else { Health::Good };
    let color = health_color(ui, health);
    ui.horizontal(|ui| {
        ui.label(icon(glyph::TEMPERATURE, 18.0).color(color));
        ui.label(RichText::new(format!("{temperature} °C")).family(semibold()).size(20.0));
        ui.add_space(8.0);
        // 0 to 100 °C, with a mark where the warning starts.
        let (rect, _) = ui.allocate_exact_size(vec2(160.0, 16.0), Sense::hover());
        let bar = rect.shrink2(vec2(0.0, 5.0));
        let x = |celsius: i32| bar.left() + bar.width() * celsius.clamp(0, 100) as f32 / 100.0;
        let painter = ui.painter();
        painter.rect_filled(bar, 3.0, ui.visuals().extreme_bg_color);
        painter.rect_filled(bar.with_max_x(x(temperature)), 3.0, color);
        painter.vline(x(warning), rect.y_range(), Stroke::new(2.0, ui.visuals().weak_text_color()));
        ui.add_space(8.0);
        ui.weak(format!("Warning at {warning} °C"));
    });
}

fn facts(ui: &mut egui::Ui, disk: &Disk) {
    let smart = disk.smart.as_ref().ok();
    let count = |value: Option<u128>| value.map(grouped);
    let bytes = |value: Option<u128>| value.map(bytes_text);
    let known = |value: &str| (!value.is_empty()).then(|| value.to_owned());
    let mut facts = vec![
        (glyph::HOURS, "Power-on hours", count(smart.and_then(|s| s.power_on_hours))),
        (glyph::READS, "Total host reads", bytes(smart.and_then(|s| s.bytes_read))),
        (glyph::SERIAL, "Serial number", known(&disk.serial)),
        (glyph::POWER, "Power-on count", count(smart.and_then(|s| s.power_on_count))),
        (glyph::WRITES, "Total host writes", bytes(smart.and_then(|s| s.bytes_written))),
        (glyph::FIRMWARE, "Firmware", known(&disk.firmware)),
    ];
    if let Some(rotation) = &disk.rotation {
        facts.push((glyph::ROTATION, "Rotation rate", Some(rotation.clone())));
    }
    if smart.is_none() {
        facts.retain(|(_, _, value)| value.is_some());
    }

    const COLUMNS: usize = 3;
    // Keeps the columns together in a wide window.
    ui.set_max_width(ui.available_width().min(640.0));
    ui.columns(COLUMNS, |columns| {
        for (index, (glyph, name, value)) in facts.into_iter().enumerate() {
            let ui = &mut columns[index % COLUMNS];
            ui.horizontal_top(|ui| {
                ui.label(icon(glyph, 16.0).color(ui.visuals().weak_text_color()));
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.label(RichText::new(name).small().weak());
                    let value = match value {
                        Some(value) => RichText::new(value).family(semibold()),
                        None => RichText::new("Not reported").weak(),
                    };
                    ui.add(egui::Label::new(value).truncate());
                });
            });
            ui.add_space(8.0);
        }
    });
}

fn attribute_table(ui: &mut egui::Ui, attributes: &[Attribute]) {
    let ata = attributes.iter().any(|a| a.normalized.is_some());
    // Right-aligned, with room for the scroll bar after the last column.
    let number = |ui: &mut egui::Ui, text: RichText, last: bool| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.add_space(if last { 10.0 } else { 0.0 });
            ui.label(text);
        });
    };
    let mut table = TableBuilder::new(ui)
        .striped(true)
        .auto_shrink(false)
        .cell_layout(Layout::left_to_right(Align::Center))
        .column(Column::exact(88.0))
        .column(Column::exact(32.0))
        .column(Column::remainder().clip(true));
    if ata {
        table = table.columns(Column::exact(64.0), 3);
    }
    table
        .column(Column::exact(130.0))
        .header(24.0, |mut header| {
            for name in ["  Status", "ID", "Attribute"] {
                header.col(|ui| _ = ui.weak(name));
            }
            let numbers: &[&str] =
                if ata { &["Current", "Worst", "Threshold", "Raw (hex)"] } else { &["Raw value"] };
            for name in numbers {
                let last = Some(name) == numbers.last();
                header.col(|ui| number(ui, RichText::new(*name).weak(), last));
            }
        })
        .body(|body| {
            body.rows(22.0, attributes.len(), |mut row| {
                let attribute = &attributes[row.index()];
                row.col(|ui| {
                    let color = health_color(ui, attribute.health);
                    ui.add_space(8.0);
                    let (dot, _) = ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
                    ui.painter().circle_filled(dot.center(), 4.0, color);
                    let state = RichText::new(format!("{:?}", attribute.health));
                    ui.label(match attribute.health {
                        Health::Good | Health::Unknown => state.weak(),
                        Health::Caution | Health::Bad => state.color(color).family(semibold()),
                    });
                });
                row.col(|ui| _ = ui.weak(format!("{:02X}", attribute.id)));
                row.col(|ui| _ = ui.label(attribute.name));
                for value in attribute.normalized.iter().flatten() {
                    row.col(|ui| number(ui, value.to_string().into(), false));
                }
                let raw = attribute.raw;
                let raw = if ata { format!("{raw:012X}") } else { grouped(raw) };
                row.col(|ui| number(ui, raw.into(), true));
            });
        });
}

// ---------------------------------------------------------------- Text

fn temperature_text(smart: &Smart) -> String {
    smart.temperature.map_or(String::new(), |t| format!("{t} °C"))
}

/// 1234567 becomes "1,234,567".
fn grouped(value: u128) -> String {
    let digits = value.to_string();
    let mut text = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

/// Decimal units, as printed on the drive's label.
fn bytes_text(bytes: u128) -> String {
    let gigabytes = bytes as f64 / 1e9;
    if gigabytes >= 1000.0 {
        format!("{:.2} TB", gigabytes / 1000.0)
    } else {
        format!("{gigabytes:.1} GB")
    }
}

/// False if the user declined the UAC prompt.
fn restart_as_admin() -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
    use windows_sys::w;

    let Ok(exe) = std::env::current_exe() else { return false };
    let exe: Vec<u16> = exe.as_os_str().encode_wide().chain([0]).collect();
    let null = std::ptr::null();
    let result = unsafe {
        ShellExecuteW(std::ptr::null_mut(), w!("runas"), exe.as_ptr(), null, null, SW_SHOWNORMAL)
    };
    result as usize > 32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sectors_match_the_share() {
        assert_eq!([0, 1, 80, 84, 100].map(|percent| lit_sectors(percent, 100)), [0, 1, 32, 34, 40]);
        assert_eq!(lit_sectors(u64::MAX, u64::MAX), SECTORS);
    }

    #[test]
    fn digits_are_grouped() {
        assert_eq!([0, 999, 1_000, 63_128, 1_840_765_569].map(grouped), ["0", "999", "1,000", "63,128", "1,840,765,569"]);
    }
}
