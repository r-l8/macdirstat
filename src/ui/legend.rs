use std::cmp::Reverse;

use egui::{Color32, RichText, Stroke, StrokeKind, vec2};

use crate::format_size;
use crate::model::color::{ADDED, DELETED, classify};

/// Extensions listed per category before collapsing the rest into "+N more".
const MAX_EXTS_PER_CATEGORY: usize = 8;
/// Approximate brightening the treemap's cushion lighting applies, so swatches
/// look like the blocks they stand for.
const SWATCH_GAIN: f32 = 1.3;

/// (category, total bytes, [(lowercase ext, bytes, color)])
type Category = (&'static str, u64, Vec<(String, u64, Color32)>);

/// Category -> extension -> bytes legend, largest first. Case variants are merged.
pub fn show(ui: &mut egui::Ui, extensions: &[(Box<str>, u64)]) {
    let mut cats: Vec<Category> = Vec::new();
    for (ext, bytes) in extensions {
        let (cat, color) = classify(ext);
        let i = match cats.iter().position(|c| c.0 == cat) {
            Some(i) => i,
            None => {
                cats.push((cat, 0, Vec::new()));
                cats.len() - 1
            }
        };
        let entry = &mut cats[i];
        entry.1 += bytes;
        let lower = ext.to_ascii_lowercase();
        match entry.2.iter_mut().find(|e| e.0 == lower) {
            Some(e) => e.1 += bytes,
            None => entry.2.push((lower, *bytes, color)),
        }
    }
    cats.sort_by_key(|c| Reverse(c.1));

    egui::ScrollArea::vertical()
        .auto_shrink([false; 2])
        .show(ui, |ui| {
            for (cat, total, mut exts) in cats {
                exts.sort_by_key(|e| Reverse(e.1));
                row(ui, None, None, RichText::new(cat).strong(), total);
                for (ext, bytes, color) in exts.iter().take(MAX_EXTS_PER_CATEGORY) {
                    let label = if ext.starts_with('(') {
                        ext.clone()
                    } else {
                        format!(".{ext}")
                    };
                    row(ui, Some(*color), None, RichText::new(label), *bytes);
                }
                if exts.len() > MAX_EXTS_PER_CATEGORY {
                    let rest = &exts[MAX_EXTS_PER_CATEGORY..];
                    let rest_bytes = rest.iter().map(|e| e.1).sum();
                    let label = format!("+{} more", rest.len());
                    row(ui, None, None, RichText::new(label).weak(), rest_bytes);
                }
                ui.add_space(6.0);
            }

            ui.separator();
            let grey = Some(Color32::from_gray(120));
            let deleted = RichText::new("Deleted since first scan");
            row(ui, grey, Some(DELETED), deleted, 0);
            let added = RichText::new("Added since first scan");
            row(ui, grey, Some(ADDED), added, 0);
        });
}

/// One legend line: optional swatch with optional outline, label, right-aligned
/// size (omitted when 0).
fn row(
    ui: &mut egui::Ui,
    fill: Option<Color32>,
    outline: Option<Color32>,
    label: RichText,
    bytes: u64,
) {
    ui.horizontal(|ui| {
        if let Some(fill) = fill {
            let (rect, _) = ui.allocate_exact_size(vec2(12.0, 12.0), egui::Sense::hover());
            ui.painter().rect_filled(rect, 2.0, gain(fill));
            if let Some(o) = outline {
                ui.painter()
                    .rect_stroke(rect, 2.0, Stroke::new(2.0_f32, o), StrokeKind::Inside);
            }
        }
        ui.label(label);
        if bytes > 0 {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(RichText::new(format_size(bytes)).weak());
            });
        }
    });
}

fn gain(c: Color32) -> Color32 {
    let f = |v: u8| (v as f32 * SWATCH_GAIN).min(255.0) as u8;
    Color32::from_rgb(f(c.r()), f(c.g()), f(c.b()))
}
