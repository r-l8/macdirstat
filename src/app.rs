use std::path::{Path, PathBuf};
use std::time::Instant;

use eframe::egui;

use crate::format_size;
use crate::model::color::{ColorMap, DELETED};
use crate::model::tree::{FileTree, TreePath};
use crate::ui;

pub struct App {
    state: AppState,
    /// Kept on App so it survives rescans.
    show_legend: bool,
    /// Size mode (on disk vs apparent), kept across rescans.
    on_disk: bool,
    #[cfg(target_os = "macos")]
    about_configured: bool,
}

enum AppState {
    WaitingForPicker { frames: u8 },
    Scanning {
        path: PathBuf,
        start_time: Instant,
        /// Previous tree of the same root, diffed against to mark deleted entries.
        prev: Option<FileTree>,
    },
    Loaded(Box<LoadedState>),
}

struct LoadedState {
    tree: FileTree,
    color_map: ColorMap,
    selected: Option<TreePath>,
    scan_time_ms: f64,
    cached_layout_rect: Option<egui::Rect>,
    treemap_texture: Option<egui::TextureHandle>,
    pending_scan: Option<PathBuf>,
    /// Right-click seen last frame; the menu pops up once the selection is painted.
    context_menu: bool,
}

impl App {
    pub fn new(_cc: &eframe::CreationContext<'_>, initial_path: Option<String>) -> Self {
        let mut app = Self {
            state: AppState::WaitingForPicker { frames: 2 },
            show_legend: false,
            on_disk: true,
            #[cfg(target_os = "macos")]
            about_configured: false,
        };
        if let Some(path) = initial_path {
            app.start_scan(PathBuf::from(path), None);
        }
        app
    }

    fn start_scan(&mut self, path: PathBuf, prev: Option<FileTree>) {
        self.state = AppState::Scanning {
            path,
            start_time: Instant::now(),
            prev,
        };
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Global blue selection highlight
        ctx.style_mut(|style| {
            style.visuals.selection.bg_fill = egui::Color32::from_rgb(56, 132, 244);
        });

        // Configure the native About panel text on the first frame.
        #[cfg(target_os = "macos")]
        if !self.about_configured {
            self.about_configured = true;
            configure_about_panel_text();
        }

        // Scanning is synchronous — blocks the UI thread
        if let AppState::Scanning {
            path,
            start_time,
            prev,
        } = &mut self.state
        {
            let mut tree = FileTree::scan(path);
            let scan_time_ms = start_time.elapsed().as_secs_f64() * 1000.0;
            tree.set_on_disk(self.on_disk);
            if let Some(prev) = prev.take() {
                tree.merge_prev(prev);
            }
            let color_map = ColorMap::from_extensions(&tree.extensions);
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!(
                "MacDirStat - {}",
                path.display()
            )));
            // cause the tree view to refresh
            reset_tree_state(ctx);
            self.state = AppState::Loaded(Box::new(LoadedState {
                tree,
                color_map,
                selected: None,
                scan_time_ms,
                cached_layout_rect: None,
                treemap_texture: None,
                pending_scan: None,
                context_menu: false,
            }));
        }

        match &mut self.state {
            AppState::WaitingForPicker { frames } => {
                show_empty_panes(ctx);

                if *frames > 0 {
                    *frames -= 1;
                    ctx.request_repaint();
                } else if *frames == 0 {
                    // Prevent re-entry after the blocking dialog returns
                    *frames = u8::MAX;
                    let result = pick_folder_at_home();
                    if let Some(path) = result {
                        self.start_scan(path, None);
                    } else {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
                // frames == u8::MAX: dialog was dismissed, waiting for close
            }
            AppState::Scanning { .. } => {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.centered_and_justified(|ui| {
                        ui.heading("Scanning...");
                    });
                });
            }
            AppState::Loaded(loaded) => {
                handle_delete(loaded, ctx);
                handle_context_menu(loaded);
                loaded
                    .as_mut()
                    .show_panels(ctx, &mut self.show_legend, &mut self.on_disk);
                if loaded.context_menu {
                    ctx.request_repaint();
                }
            }
        }

        // Handle ⌘O and pending scans from breadcrumb menu (outside the match
        // to avoid borrow conflicts with self.state).
        if let AppState::Loaded(loaded) = &mut self.state {
            let (cmd_o, cmd_n, cmd_l) = ctx.input(|i| {
                let cmd = i.modifiers.command;
                (
                    i.key_pressed(egui::Key::O) && cmd,
                    i.key_pressed(egui::Key::N) && cmd,
                    i.key_pressed(egui::Key::L) && cmd,
                )
            });
            if cmd_n {
                spawn_window(None);
            }
            if cmd_l {
                self.show_legend = !self.show_legend;
            }
            let path = if cmd_o {
                pick_folder()
            } else {
                loaded.pending_scan.take()
            };
            if let Some(path) = path {
                // Rescanning the same root diffs against the old tree to mark changes.
                let keep = Path::new(&loaded.tree.root_path) == path;
                let old = std::mem::replace(
                    &mut self.state,
                    AppState::WaitingForPicker { frames: u8::MAX },
                );
                let prev = match old {
                    AppState::Loaded(l) if keep => Some(l.tree),
                    _ => None,
                };
                self.start_scan(path, prev);
            }
        }
    }
}

impl LoadedState {
    fn show_panels(&mut self, ctx: &egui::Context, show_legend: &mut bool, on_disk: &mut bool) {
        self.show_status_bar(ctx, show_legend, on_disk);
        self.show_tree_panel(ctx);
        self.show_central_panel(ctx, *show_legend);
    }

    fn show_status_bar(&mut self, ctx: &egui::Context, show_legend: &mut bool, on_disk: &mut bool) {
        egui::TopBottomPanel::bottom("status_bar").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(format!(
                    "{} Files",
                    format_file_count(self.tree.root.file_count)
                ));
                ui.separator();
                ui.label(format!(
                    "{} Scanned in {:.0}ms",
                    format_size(self.tree.root.size),
                    self.scan_time_ms,
                ));
                let deleted_size = self.tree.root.deleted_size;
                if deleted_size > 0 {
                    ui.separator();
                    ui.label(
                        egui::RichText::new(format!("{} Deleted", format_size(deleted_size)))
                            .color(DELETED),
                    );
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    // Deleted entries can't be deleted or revealed.
                    let has_selection = self
                        .selected
                        .as_ref()
                        .and_then(|p| self.tree.root.resolve_path(p))
                        .is_some_and(|n| !n.deleted);

                    let trash_text = egui::RichText::new("\u{1F5D1}").color(if has_selection {
                        egui::Color32::from_rgb(220, 60, 60)
                    } else {
                        egui::Color32::from_rgb(160, 120, 120)
                    });
                    let trash_btn = ui.add_enabled(has_selection, egui::Button::new(trash_text));
                    if trash_btn.clicked()
                        && let Some(target) = self
                            .selected
                            .as_ref()
                            .and_then(|sp| DeleteTarget::from_selection(&self.tree, sp))
                        && native_confirm_delete(
                            target.name(),
                            target.size,
                            &target.fs_path,
                            target.is_dir,
                        )
                    {
                        execute_delete(self, &target, false);
                    }

                    let reveal_btn = ui.add_enabled(
                        has_selection,
                        egui::Button::new("\u{1F50D} Reveal in Finder"),
                    );
                    if reveal_btn.clicked()
                        && let Some(sel_path) = self.selected.as_ref()
                        && let Some(fs_path) = self.tree.build_fs_path(sel_path)
                    {
                        reveal_in_finder(&fs_path);
                    }

                    let rescan_btn = ui.add(egui::Button::new("\u{1F504} Rescan"));
                    if rescan_btn.clicked() {
                        self.pending_scan = Some(PathBuf::from(&self.tree.root_path));
                    }
                    if self.tree.modified && ui.button("Clear Modifications").clicked() {
                        self.tree.clear_modifications();
                        // Child indices changed, so drop index-path keyed state.
                        self.selected = None;
                        self.cached_layout_rect = None;
                        self.treemap_texture = None;
                        reset_tree_state(ctx);
                    }
                    ui.toggle_value(show_legend, "Legend")
                        .on_hover_text("Show or hide the legend (Cmd-L)");
                    let size_btn = ui
                        .toggle_value(on_disk, "On Disk")
                        .on_hover_text("Bytes allocated on disk; off shows apparent (logical) size");
                    if size_btn.changed() {
                        self.tree.set_on_disk(*on_disk);
                        // Child order changed, so drop index-path keyed state.
                        self.selected = None;
                        self.cached_layout_rect = None;
                        self.treemap_texture = None;
                        reset_tree_state(ctx);
                    }
                });
            });
        });
    }

    fn show_tree_panel(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("tree_view")
            .default_width(300.0)
            .min_width(250.0)
            .show_separator_line(false)
            .frame(
                egui::Frame::side_top_panel(ctx.style().as_ref())
                    .inner_margin(egui::Margin::from(8)),
            )
            .show(ctx, |ui| {
                ui::tree_view::show(ui, &self.tree.root, &mut self.selected, &mut self.context_menu);
            });
    }

    /// Breadcrumb across the top; treemap and (optional) legend side by side below it.
    fn show_central_panel(&mut self, ctx: &egui::Context, show_legend: bool) {
        egui::CentralPanel::default().show(ctx, |ui| {
            let mut new_scan_path: Option<PathBuf> = None;
            self.show_breadcrumb(ui, &mut new_scan_path);
            ui.add_space(2.0);
            if let Some(path) = new_scan_path {
                self.pending_scan = Some(path);
            }

            if show_legend {
                egui::SidePanel::right("legend")
                    .default_width(220.0)
                    .min_width(160.0)
                    .frame(egui::Frame::new().inner_margin(egui::Margin {
                        left: 8,
                        ..egui::Margin::ZERO
                    }))
                    .show_inside(ui, |ui| {
                        ui::legend::show(ui, &self.tree.extensions);
                    });
            }
            egui::CentralPanel::default()
                .frame(egui::Frame::new())
                .show_inside(ui, |ui| {
                    ui::treemap_view::show(
                        ui,
                        &mut self.tree,
                        &mut self.selected,
                        &mut self.context_menu,
                        &self.color_map,
                        &mut self.cached_layout_rect,
                        &mut self.treemap_texture,
                    );
                });
        });
    }

    fn show_breadcrumb(&self, ui: &mut egui::Ui, new_scan_path: &mut Option<PathBuf>) {
        const SEP: &str = " \u{203A} ";
        const SPACING: f32 = 2.0;
        let segments: Vec<&str> = self
            .tree
            .root_path
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        let last_idx = segments.len().saturating_sub(1);

        // Measure the row, then elide segments [lo, hi) outward from the middle
        // until it fits. The last segment (with the menu) is never elided.
        let w = |text: &str, size: f32| {
            let font = egui::FontId::proportional(size);
            let galley =
                ui.fonts(|f| f.layout_no_wrap(text.to_owned(), font, egui::Color32::WHITE));
            galley.size().x + SPACING
        };
        let sep_w = w(SEP, 13.0);
        let seg_w: Vec<f32> = segments
            .iter()
            .enumerate()
            .map(|(i, s)| {
                if i == last_idx {
                    w(s, 14.0) + 14.0
                } else {
                    w(s, 13.0) + sep_w
                }
            })
            .collect();
        let full_w =
            w("\u{1F4BB}", 13.0) + w("Macintosh HD", 13.0) + sep_w + seg_w.iter().sum::<f32>();
        let dots_w = w("...", 13.0) + sep_w;
        let avail = ui.available_width();
        let fits = |lo: usize, hi: usize| {
            let cut: f32 = seg_w[lo..hi].iter().sum();
            full_w - cut + if hi > lo { dots_w } else { 0.0 } <= avail
        };
        let center = last_idx / 2;
        let (mut lo, mut hi) = (center, center);
        while !fits(lo, hi) {
            if hi < last_idx && (hi - center <= center - lo || lo == 0) {
                hi += 1;
            } else if lo > 0 {
                lo -= 1;
            } else {
                break;
            }
        }

        // Wrapped, so a path that still doesn't fit can't widen the panel.
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = SPACING;
            ui.label(egui::RichText::new("\u{1F4BB}").size(13.0));
            if !segments.is_empty() {
                ui.label(egui::RichText::new("Macintosh HD").size(13.0));
                ui.label(
                    egui::RichText::new(SEP)
                        .size(13.0)
                        .color(egui::Color32::GRAY),
                );
            }
            for (i, seg) in segments.iter().enumerate() {
                if i >= lo && i < hi {
                    if i == lo {
                        ui.label(egui::RichText::new("...").size(13.0))
                            .on_hover_text(&self.tree.root_path);
                        ui.label(
                            egui::RichText::new(SEP)
                                .size(13.0)
                                .color(egui::Color32::GRAY),
                        );
                    }
                    continue;
                }
                if i == last_idx {
                    let blue = egui::Color32::from_rgb(56, 132, 244);
                    let text = egui::RichText::new(*seg).size(14.0).strong().color(blue);
                    let resp = ui.add(egui::Label::new(text).sense(egui::Sense::click()));

                    let chevron_center =
                        egui::pos2(resp.rect.right() + 6.0, resp.rect.center().y + 1.0);
                    let s = 3.0;
                    ui.painter().add(egui::Shape::convex_polygon(
                        vec![
                            egui::pos2(chevron_center.x - s, chevron_center.y - s),
                            egui::pos2(chevron_center.x + s, chevron_center.y - s),
                            egui::pos2(chevron_center.x, chevron_center.y + s),
                        ],
                        blue,
                        egui::Stroke::NONE,
                    ));
                    ui.add_space(14.0);

                    let menu_id = resp.id.with("breadcrumb_menu");
                    if resp.clicked() {
                        ui.memory_mut(|m| m.toggle_popup(menu_id));
                    }
                    egui::popup_below_widget(
                        ui,
                        menu_id,
                        &resp,
                        egui::PopupCloseBehavior::CloseOnClick,
                        |ui| {
                            ui.set_min_width(200.0);
                            if ui.button("\u{1F4C2}  Open Folder\u{2026}").clicked()
                                && let Some(path) = pick_folder()
                            {
                                *new_scan_path = Some(path);
                            }
                            if ui.button("New Window").clicked() {
                                spawn_window(None);
                            }
                            if ui.button("Duplicate Window").clicked() {
                                spawn_window(Some(Path::new(&self.tree.root_path)));
                            }
                            if segments.len() > 1 {
                                ui.separator();
                                let mut path = PathBuf::from("/");
                                for (j, ancestor) in segments[..last_idx].iter().enumerate() {
                                    path.push(ancestor);
                                    let indent = "  ".repeat(j);
                                    let label = format!("{indent}\u{1F4C1}  {ancestor}");
                                    if ui.button(&label).clicked() {
                                        *new_scan_path = Some(path.clone());
                                    }
                                }
                            }
                        },
                    );
                } else {
                    ui.label(egui::RichText::new(*seg).size(13.0));
                    ui.label(
                        egui::RichText::new(SEP)
                            .size(13.0)
                            .color(egui::Color32::GRAY),
                    );
                }
            }
        });
    }
}

/// Snapshot of a node's metadata needed for deletion.
struct DeleteTarget {
    sel_path: TreePath,
    fs_path: std::path::PathBuf,
    is_dir: bool,
    size: u64,
}

impl DeleteTarget {
    /// Resolve the selected node into a DeleteTarget, or None if the path is
    /// invalid or the node is already deleted.
    fn from_selection(tree: &FileTree, sel_path: &[usize]) -> Option<Self> {
        let fs_path = tree.build_fs_path(sel_path)?;
        let node = tree.root.resolve_path(sel_path)?;
        if node.deleted {
            return None;
        }
        Some(Self {
            sel_path: sel_path.to_vec(),
            fs_path,
            is_dir: node.is_dir,
            size: node.size,
        })
    }

    fn name(&self) -> &str {
        self.fs_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
    }
}

/// Handle Delete/Backspace when something is selected.
/// ⌘Delete: delete immediately (no confirmation).
/// Delete alone: show native confirmation dialog.
fn handle_delete(loaded: &mut LoadedState, ctx: &egui::Context) {
    let Some(sel_path) = loaded.selected.as_ref() else {
        return;
    };
    let (cmd_delete, bare_delete) = ctx.input(|i| {
        let del = i.key_pressed(egui::Key::Delete) || i.key_pressed(egui::Key::Backspace);
        let cmd = i.modifiers.command;
        (del && cmd, del && !cmd)
    });
    if !(cmd_delete || bare_delete) {
        return;
    }
    let Some(target) = DeleteTarget::from_selection(&loaded.tree, sel_path) else {
        return;
    };
    if !cmd_delete
        && !native_confirm_delete(target.name(), target.size, &target.fs_path, target.is_dir)
    {
        return;
    }
    execute_delete(loaded, &target, false);
}

/// Pop up the Finder-style menu for the right-clicked (now selected) item.
fn handle_context_menu(loaded: &mut LoadedState) {
    if !std::mem::take(&mut loaded.context_menu) {
        return;
    }
    let Some(target) = loaded
        .selected
        .as_ref()
        .and_then(|sp| DeleteTarget::from_selection(&loaded.tree, sp))
    else {
        return;
    };
    match finder_context_menu(&target.fs_path) {
        Some(MenuAction::Trash) => execute_delete(loaded, &target, true),
        Some(MenuAction::Delete)
            if native_confirm_delete(target.name(), target.size, &target.fs_path, target.is_dir) =>
        {
            execute_delete(loaded, &target, false)
        }
        _ => {}
    }
}

fn execute_delete(loaded: &mut LoadedState, target: &DeleteTarget, trash: bool) {
    let result = if trash {
        move_to_trash(&target.fs_path)
    } else if target.is_dir {
        std::fs::remove_dir_all(&target.fs_path)
    } else {
        std::fs::remove_file(&target.fs_path)
    };
    match result {
        Ok(()) => {
            loaded.tree.mark_deleted_at_path(&target.sel_path);
            // Legend totals only; colors don't depend on them.
            loaded.tree.rebuild_extensions();
            loaded.selected = next_selection_after_delete(&loaded.tree.root, &target.sel_path);
            loaded.cached_layout_rect = None;
            loaded.treemap_texture = None;
        }
        Err(e) => {
            eprintln!("Failed to delete {:?}: {}", target.fs_path, e);
        }
    }
}

/// Render the three-pane layout with empty panels (same IDs as Loaded state).
fn show_empty_panes(ctx: &egui::Context) {
    egui::TopBottomPanel::bottom("status_bar").show(ctx, |_ui| {});

    egui::SidePanel::left("tree_view")
        .default_width(300.0)
        .min_width(250.0)
        .show_separator_line(false)
        .frame(
            egui::Frame::side_top_panel(ctx.style().as_ref()).inner_margin(egui::Margin::from(8)),
        )
        .show(ctx, |ui| {
            ui::tree_view::show_branding(ui);
        });

    egui::CentralPanel::default().show(ctx, |_ui| {});
}

/// After deleting the node at `deleted_path` (which stays as a deleted entry),
/// select its next sibling, or keep it selected if it is the last one.
fn next_selection_after_delete(
    root: &crate::model::tree::FileNode,
    deleted_path: &[usize],
) -> Option<TreePath> {
    let (&deleted_idx, parent_path) = deleted_path.split_last()?;
    let parent = root.resolve_path(parent_path)?;
    let mut path = deleted_path.to_vec();
    if deleted_idx + 1 < parent.children.len() {
        path[parent_path.len()] = deleted_idx + 1;
    }
    Some(path)
}

/// Open another independent window by launching a new process of this binary.
/// Drop egui memory keyed by tree index paths (expand state, last selection),
/// keeping the user-set panel widths.
fn reset_tree_state(ctx: &egui::Context) {
    use egui::containers::panel::PanelState;
    let panels = ["tree_view", "legend"].map(|n| (egui::Id::new(n), PanelState::load(ctx, egui::Id::new(n))));
    ctx.data_mut(|d| {
        d.clear();
        for (id, state) in panels {
            if let Some(state) = state {
                d.insert_persisted(id, state);
            }
        }
    });
}

fn spawn_window(path: Option<&Path>) {
    let result = std::env::current_exe().and_then(|exe| {
        std::process::Command::new(exe).args(path).spawn()
    });
    match result {
        // Reap the child when it exits so it doesn't linger as a zombie.
        Ok(mut child) => {
            std::thread::spawn(move || child.wait());
        }
        Err(e) => eprintln!("Failed to open new window: {}", e),
    }
}

fn reveal_in_finder(path: &std::path::Path) {
    if let Err(e) = std::process::Command::new("open")
        .arg("-R")
        .arg(path)
        .spawn()
    {
        eprintln!("Failed to reveal {:?} in Finder: {}", path, e);
    }
}

enum MenuAction {
    Open,
    OpenWith(String),
    Trash,
    Delete,
    Info,
    QuickLook,
    Copy,
    CopyPath,
    Share,
    Reveal,
    /// Service name as NSPerformService takes it.
    Service(String),
}

/// Native Finder-style context menu at the mouse for `path`. Runs the picked action,
/// except Trash and Delete, which are returned for the caller to apply to the tree.
fn finder_context_menu(path: &Path) -> Option<MenuAction> {
    use crate::objc_ffi::*;
    use std::ffi::CStr;
    use std::ptr::null_mut;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NSPoint {
        x: f64,
        y: f64,
    }
    #[repr(C)]
    struct NSRect {
        origin: NSPoint,
        size: NSPoint,
    }

    // Target for every item's `pick:` action; records the chosen item.
    static PICKED: AtomicUsize = AtomicUsize::new(0);
    static TARGET: OnceLock<usize> = OnceLock::new();
    extern "C" fn pick(_this: Id, _cmd: Sel, sender: Id) {
        PICKED.store(sender as usize, Ordering::Relaxed);
    }

    unsafe {
        let sel = |s: &CStr| sel_registerName(s.as_ptr());
        let cls = |s: &CStr| objc_getClass(s.as_ptr());
        let rs = |s: Id| {
            let p = send0(s, sel(c"UTF8String")) as *const i8;
            if p.is_null() { String::new() } else { CStr::from_ptr(p).to_string_lossy().into_owned() }
        };
        let pick_sel = sel(c"pick:");
        let target = *TARGET.get_or_init(|| {
            let c = objc_allocateClassPair(cls(c"NSObject"), c"MDSMenuTarget".as_ptr(), 0);
            class_addMethod(c, pick_sel, pick as *const (), c"v@:@".as_ptr());
            objc_registerClassPair(c);
            send0(c, sel(c"new")) as usize
        }) as Id;

        let add_item: unsafe extern "C" fn(Id, Sel, Id, Sel, Id) -> Id = msg_fn();
        let new_item = |m: Id, title: &str, action: Sel| {
            add_item(m, sel(c"addItemWithTitle:action:keyEquivalent:"), nsstring(title), action, nsstring(""))
        };
        let mut items: Vec<(Id, MenuAction)> = Vec::new();
        let mut add = |m: Id, title: &str, image: Id, act: MenuAction| {
            let it = new_item(m, title, pick_sel);
            send1(it, sel(c"setTarget:"), target);
            send1(it, sel(c"setImage:"), image);
            items.push((it, act));
        };
        let symbol = |name: &str| {
            send2(cls(c"NSImage"), sel(c"imageWithSystemSymbolName:accessibilityDescription:"), nsstring(name), null_mut())
        };
        let sep = |m: Id| {
            send1(m, sel(c"addItem:"), send0(cls(c"NSMenuItem"), sel(c"separatorItem")));
        };

        let menu = send0(cls(c"NSMenu"), sel(c"new"));
        let ws = send0(cls(c"NSWorkspace"), sel(c"sharedWorkspace"));
        let app_icon = |app: &str| {
            let icon = send1(ws, sel(c"iconForFile:"), nsstring(app));
            let set_size: unsafe extern "C" fn(Id, Sel, NSPoint) = msg_fn();
            set_size(icon, sel(c"setSize:"), NSPoint { x: 16.0, y: 16.0 });
            icon
        };
        let fm = send0(cls(c"NSFileManager"), sel(c"defaultManager"));
        let url = file_url(path);
        let name = path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());

        add(menu, "Open", symbol("arrow.up.forward.app"), MenuAction::Open);
        let apps = send1(ws, sel(c"URLsForApplicationsToOpenURL:"), url);
        let n = send0(apps, sel(c"count")) as usize;
        if n > 0 {
            let at: unsafe extern "C" fn(Id, Sel, usize) -> Id = msg_fn();
            let default = rs(send0(send1(ws, sel(c"URLForApplicationToOpenURL:"), url), sel(c"path")));
            let sub = send0(cls(c"NSMenu"), sel(c"new"));
            for i in 0..n {
                let app = rs(send0(at(apps, sel(c"objectAtIndex:"), i), sel(c"path")));
                let mut title = rs(send1(fm, sel(c"displayNameAtPath:"), nsstring(&app)));
                if app == default {
                    title.push_str(" (default)");
                }
                add(sub, &title, app_icon(&app), MenuAction::OpenWith(app));
            }
            let it = new_item(menu, "Open With", null_mut());
            send1(it, sel(c"setImage:"), symbol("square.grid.2x2"));
            send2_void(menu, sel(c"setSubmenu:forItem:"), sub, it);
        }
        sep(menu);
        add(menu, "Move to Trash", symbol("trash"), MenuAction::Trash);
        add(menu, "Delete Permanently...", symbol("xmark.bin"), MenuAction::Delete);
        sep(menu);
        add(menu, "Get Info", symbol("info.circle"), MenuAction::Info);
        add(menu, &format!("Quick Look \"{name}\""), symbol("eye"), MenuAction::QuickLook);
        sep(menu);
        add(menu, &format!("Copy \"{name}\""), symbol("doc.on.doc"), MenuAction::Copy);
        add(menu, "Copy as Pathname", symbol("doc.on.clipboard"), MenuAction::CopyPath);
        add(menu, "Share...", symbol("square.and.arrow.up"), MenuAction::Share);
        sep(menu);
        add(menu, "Reveal in Finder", symbol("folder"), MenuAction::Reveal);
        let services = file_services(path);
        if !services.is_empty() {
            sep(menu);
            let sub = send0(cls(c"NSMenu"), sel(c"new"));
            for (title, service, app) in services {
                add(sub, &title, app_icon(&app), MenuAction::Service(service));
            }
            let it = new_item(menu, "Services", null_mut());
            send1(it, sel(c"setImage:"), symbol("gearshape"));
            send2_void(menu, sel(c"setSubmenu:forItem:"), sub, it);
        }

        // Blocks in a nested event loop until the menu closes.
        let mouse_loc: unsafe extern "C" fn(Id, Sel) -> NSPoint = msg_fn();
        let at = mouse_loc(cls(c"NSEvent"), sel(c"mouseLocation"));
        let popup: unsafe extern "C" fn(Id, Sel, Id, NSPoint, Id) = msg_fn();
        PICKED.store(0, Ordering::Relaxed);
        popup(menu, sel(c"popUpMenuPositioningItem:atLocation:inView:"), null_mut(), at, null_mut());
        let picked = PICKED.load(Ordering::Relaxed) as Id;
        let (_, act) = items.into_iter().find(|(it, _)| *it == picked)?;

        let run = |cmd: &str, args: &[&std::ffi::OsStr]| {
            match std::process::Command::new(cmd)
                .args(args)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                Ok(mut child) => {
                    std::thread::spawn(move || child.wait());
                }
                Err(e) => eprintln!("Failed to run {cmd}: {e}"),
            }
        };
        let p = path.as_os_str();
        match act {
            MenuAction::Open => run("open", &[p]),
            MenuAction::OpenWith(app) => run("open", &["-a".as_ref(), app.as_ref(), p]),
            MenuAction::Trash | MenuAction::Delete => return Some(act),
            // No public API for Finder's info window; ask Finder over Apple Events.
            MenuAction::Info => run("osascript", &[
                "-e".as_ref(), "on run argv".as_ref(),
                "-e".as_ref(), "tell application \"Finder\" to open information window of (POSIX file (item 1 of argv) as alias)".as_ref(),
                "-e".as_ref(), "tell application \"Finder\" to activate".as_ref(),
                "-e".as_ref(), "end run".as_ref(),
                p,
            ]),
            MenuAction::QuickLook => run("qlmanage", &["-p".as_ref(), p]),
            MenuAction::Copy | MenuAction::CopyPath => {
                let obj = if matches!(act, MenuAction::Copy) { url } else { nsstring(&path.to_string_lossy()) };
                let pb = send0(cls(c"NSPasteboard"), sel(c"generalPasteboard"));
                send0(pb, sel(c"clearContents"));
                send1(pb, sel(c"writeObjects:"), send1(cls(c"NSArray"), sel(c"arrayWithObject:"), obj));
            }
            MenuAction::Share => {
                // Anchor the share picker where the menu was opened.
                let app = send0(cls(c"NSApplication"), sel(c"sharedApplication"));
                let win = send0(app, sel(c"keyWindow"));
                let view = send0(win, sel(c"contentView"));
                if !view.is_null() {
                    let from_screen: unsafe extern "C" fn(Id, Sel, NSPoint) -> NSPoint = msg_fn();
                    let to_view: unsafe extern "C" fn(Id, Sel, NSPoint, Id) -> NSPoint = msg_fn();
                    let origin = to_view(view, sel(c"convertPoint:fromView:"), from_screen(win, sel(c"convertPointFromScreen:"), at), null_mut());
                    let items = send1(cls(c"NSArray"), sel(c"arrayWithObject:"), url);
                    // Owned (+1) and never released: the picker must outlive this call.
                    let picker = send1(send0(cls(c"NSSharingServicePicker"), sel(c"alloc")), sel(c"initWithItems:"), items);
                    let show: unsafe extern "C" fn(Id, Sel, NSRect, Id, usize) = msg_fn();
                    let rect = NSRect { origin, size: NSPoint { x: 1.0, y: 1.0 } };
                    show(picker, sel(c"showRelativeToRect:ofView:preferredEdge:"), rect, view, 1); // NSRectEdgeMinY
                }
            }
            MenuAction::Reveal => reveal_in_finder(path),
            MenuAction::Service(service) => {
                let pb = send0(cls(c"NSPasteboard"), sel(c"pasteboardWithUniqueName"));
                send0(pb, sel(c"clearContents"));
                send1(pb, sel(c"writeObjects:"), send1(cls(c"NSArray"), sel(c"arrayWithObject:"), url));
                unsafe extern "C" {
                    fn NSPerformService(item: Id, pboard: Id) -> bool;
                }
                if !NSPerformService(nsstring(&service), pb) {
                    eprintln!("Service {service:?} failed");
                }
            }
        }
    }
    None
}

/// Services Finder would show for `path`, as (title, service name, app path), from
/// the pbs registry: entries declaring NSSendFileTypes the item conforms to, plus
/// generic file takers that have NSRequiredContext (without it they're off by default).
fn file_services(path: &Path) -> Vec<(String, String, String)> {
    use crate::objc_ffi::*;
    use std::ffi::{CStr, c_void};
    use std::ptr::null_mut;

    let Ok(out) = std::process::Command::new("/System/Library/CoreServices/pbs")
        .arg("-dump_pboard")
        .output()
    else {
        return Vec::new();
    };
    // OpenStep plist, except NSUUID values are NSData descriptions it can't parse.
    let text: Vec<&str> = std::str::from_utf8(&out.stdout)
        .unwrap_or("")
        .lines()
        .filter(|l| !l.contains("NSUUID = "))
        .collect();

    let mut found = Vec::new();
    unsafe {
        let sel = |s: &CStr| sel_registerName(s.as_ptr());
        let cls = |s: &CStr| objc_getClass(s.as_ptr());
        let rs = |s: Id| {
            let p = send0(s, sel(c"UTF8String")) as *const i8;
            if p.is_null() { String::new() } else { CStr::from_ptr(p).to_string_lossy().into_owned() }
        };
        let at: unsafe extern "C" fn(Id, Sel, usize) -> Id = msg_fn();
        let get = |d: Id, k: &str| send1(d, sel(c"objectForKey:"), nsstring(k));
        let len = |a: Id| send0(a, sel(c"count")) as usize;
        let is_array: unsafe extern "C" fn(Id, Sel, Id) -> bool = msg_fn();
        let strs = |a: Id| {
            if a.is_null() || !is_array(a, sel(c"isKindOfClass:"), cls(c"NSArray")) {
                return Vec::new();
            }
            (0..len(a)).map(|i| rs(at(a, sel(c"objectAtIndex:"), i))).collect::<Vec<_>>()
        };

        let data_fn: unsafe extern "C" fn(Id, Sel, usize) -> Id = msg_fn();
        let data = data_fn(nsstring(&text.join("\n")), sel(c"dataUsingEncoding:"), 4); // UTF-8
        let parse: unsafe extern "C" fn(Id, Sel, Id, usize, *mut c_void, *mut Id) -> Id = msg_fn();
        let entries = parse(
            cls(c"NSPropertyListSerialization"),
            sel(c"propertyListWithData:options:format:error:"),
            data, 0, null_mut(), null_mut(),
        );

        let get_res: unsafe extern "C" fn(Id, Sel, *mut Id, Id, *mut Id) -> bool = msg_fn();
        let mut ctype: Id = null_mut();
        get_res(file_url(path), sel(c"getResourceValue:forKey:error:"), &mut ctype, nsstring("NSURLContentTypeKey"), null_mut());
        let conforms: unsafe extern "C" fn(Id, Sel, Id) -> bool = msg_fn();

        for i in 0..len(entries) {
            let e = at(entries, sel(c"objectAtIndex:"), i);
            let item = get(e, "NSMenuItem");
            if item.is_null() || len(get(e, "NSReturnTypes")) > 0 {
                continue;
            }
            let file_types = strs(get(e, "NSSendFileTypes"));
            let ok = if file_types.is_empty() {
                !get(e, "NSRequiredContext").is_null()
                    && strs(get(e, "NSSendTypes")).iter().any(|t| t == "NSFilenamesPboardType" || t == "public.file-url")
            } else {
                file_types.iter().any(|t| {
                    let ut = send1(cls(c"UTType"), sel(c"typeWithIdentifier:"), nsstring(t));
                    !ctype.is_null() && !ut.is_null() && conforms(ctype, sel(c"conformsToType:"), ut)
                })
            };
            if !ok {
                continue;
            }
            let service = rs(get(item, "default"));
            let en = rs(get(item, "en"));
            let title = if en.is_empty() { &service } else { &en };
            let title = title.rsplit('/').next().unwrap_or(title).to_string();
            found.push((title, service, rs(get(e, "NSBundlePath"))));
        }
    }
    found.sort();
    found.dedup();
    found
}

fn file_url(path: &Path) -> crate::objc_ffi::Id {
    use crate::objc_ffi::*;
    unsafe {
        let cls = objc_getClass(c"NSURL".as_ptr());
        send1(cls, sel_registerName(c"fileURLWithPath:".as_ptr()), nsstring(&path.to_string_lossy()))
    }
}

fn move_to_trash(path: &Path) -> std::io::Result<()> {
    use crate::objc_ffi::*;
    unsafe {
        let fm = send0(objc_getClass(c"NSFileManager".as_ptr()), sel_registerName(c"defaultManager".as_ptr()));
        let trash: unsafe extern "C" fn(Id, Sel, Id, *mut Id, *mut Id) -> bool = msg_fn();
        let mut err: Id = std::ptr::null_mut();
        let sel = sel_registerName(c"trashItemAtURL:resultingItemURL:error:".as_ptr());
        if trash(fm, sel, file_url(path), std::ptr::null_mut(), &mut err) {
            return Ok(());
        }
        let desc = send0(err, sel_registerName(c"localizedDescription".as_ptr()));
        let msg = send0(desc, sel_registerName(c"UTF8String".as_ptr())) as *const i8;
        let msg = if msg.is_null() { "trash failed".into() } else { std::ffi::CStr::from_ptr(msg).to_string_lossy() };
        Err(std::io::Error::other(msg.into_owned()))
    }
}

fn format_file_count(count: u64) -> String {
    if count >= 1_000_000 {
        format!("{:.1}M", count as f64 / 1_000_000.0)
    } else if count >= 1_000 {
        // Format with comma separators
        let s = count.to_string();
        let mut result = String::new();
        for (i, c) in s.chars().rev().enumerate() {
            if i > 0 && i % 3 == 0 {
                result.push(',');
            }
            result.push(c);
        }
        result.chars().rev().collect()
    } else {
        count.to_string()
    }
}

/// Show a native macOS alert for delete confirmation. Returns true if user clicked "Delete".
fn native_confirm_delete(name: &str, size: u64, fs_path: &std::path::Path, is_dir: bool) -> bool {
    let kind = if is_dir { "directory" } else { "file" };
    let escaped_name = applescript_escape(name);
    let escaped_path = applescript_escape(&fs_path.display().to_string());
    let size_str = format_size(size);

    let mut message = format!("{} ({})\n{}", escaped_name, size_str, escaped_path);
    if is_dir {
        message.push_str("\n\nThis will permanently delete the directory and all its contents.");
    }

    let script = format!(
        r#"display alert "Delete this {}?" message "{}" as critical buttons {{"Cancel", "Delete"}} default button "Cancel""#,
        kind, message,
    );

    let output = std::process::Command::new("osascript")
        .arg("-e")
        .arg(&script)
        .output();

    match output {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            stdout.contains("button returned:Delete")
        }
        _ => false,
    }
}

/// Escape a string for use inside AppleScript double-quoted strings.
fn applescript_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Set text fields in the native About panel via the app's info dictionary.
#[cfg(target_os = "macos")]
fn configure_about_panel_text() {
    use crate::objc_ffi::*;

    unsafe {
        let bundle_cls = objc_getClass(c"NSBundle".as_ptr());
        let main_bundle = send0(bundle_cls, sel_registerName(c"mainBundle".as_ptr()));
        let info = send0(main_bundle, sel_registerName(c"infoDictionary".as_ptr()));
        let set_sel = sel_registerName(c"setObject:forKey:".as_ptr());

        send2_void(
            info,
            set_sel,
            nsstring("MacDirStat"),
            nsstring("CFBundleName"),
        );

        let version = env!("CARGO_PKG_VERSION");
        send2_void(
            info,
            set_sel,
            nsstring(version),
            nsstring("CFBundleShortVersionString"),
        );

        send2_void(
            info,
            set_sel,
            nsstring(
                "Author: Michael Strömberg\n\
                 \u{00A9} 2026 \u{2014} Licensed under GPL-3.0\n\n\
                 github.com/MichaelStromberg/macdirstat\n\
                 crates.io/crates/macdirstat",
            ),
            nsstring("NSHumanReadableCopyright"),
        );
    }
}

/// Folder picker starting at $HOME — used on startup.
fn pick_folder_at_home() -> Option<PathBuf> {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/Users".to_string());
    rfd::FileDialog::new()
        .set_title("Select folder to scan")
        .set_directory(&home)
        .pick_folder()
}

/// Folder picker — used from the breadcrumb menu.
fn pick_folder() -> Option<PathBuf> {
    rfd::FileDialog::new()
        .set_title("Select folder to scan")
        .pick_folder()
}
