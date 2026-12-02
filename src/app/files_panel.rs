// Panel de archivos: las carpetas y archivos del proyecto como árbol, con lo que el agente
// ha creado o cambiado marcado, y borrado a la papelera del sistema (recuperable).
use super::*;
use forge_core::files::Entry;
use std::collections::HashSet;
use std::sync::Arc;

/// Lo que lee el hilo del árbol: carpetas abiertas, cambios de Git y, si se busca, todos los archivos.
pub(crate) type FilesData = (
    HashMap<String, Vec<Entry>>,
    HashMap<String, char>,
    Option<Vec<String>>,
    HashSet<String>,
);

/// Ajuste donde se guarda «no volver a preguntar» antes de mandar a la papelera.
pub(super) const TRASH_NO_ASK: &str = "files-trash-no-ask";

/// Alto de la barra que queda cuando las terminales están escondidas.
const HIDDEN_BAR: f32 = 30.0;

/// Árbol de archivos (se abre desde la barra superior).
#[derive(Default)]
pub struct FilesView {
    pub open: bool,
    /// Carpetas abiertas, con su ruta relativa al proyecto («» es la raíz).
    pub expanded: HashSet<String>,
    pub listing: HashMap<String, Vec<Entry>>,
    /// Estado de Git de cada archivo con cambios (`M`, `A`, `D`, `?`…).
    pub changes: HashMap<String, char>,
    /// Lo que Git ignora entre lo que se ve en el árbol (se muestra atenuado).
    pub ignored: HashSet<String>,
    pub error: Option<String>,
    /// Ruta que espera confirmación para ir a la papelera.
    pub confirm_trash: Option<String>,
    /// Casilla «no volver a preguntar» del aviso abierto.
    pub no_ask: bool,
    pub loading: Option<Receiver<FilesData>>,
    pub loaded: Option<Instant>,
    pub dirty: bool,
    /// Texto del buscador de archivos y todos los archivos del proyecto (solo se leen al buscar).
    pub search: String,
    /// Parte de la altura que ocupa el archivo (el resto, las terminales); 0 = la de siempre.
    pub split: f32,
    /// Terminales escondidas bajo el archivo abierto (⌘J).
    pub terminal_hidden: bool,
    pub all: Vec<String>,
    /// Archivo o carpeta nuevos que se están nombrando en el árbol.
    pub new_item: Option<NewItem>,
    /// Archivo o carpeta del árbol cuyo nombre se está cambiando.
    pub renaming: Option<Renaming>,
    /// Archivo abierto al lado del árbol (la pestaña activa).
    pub viewer: Option<Viewer>,
    /// Las demás pestañas, en el orden de la fila sin la activa, y dónde va la activa en ella.
    pub parked: Vec<Viewer>,
    pub at: usize,
    /// Observador de la carpeta del proyecto: avisa de lo que cambia en disco (solo vive mientras
    /// el panel o un archivo están abiertos).
    pub watcher: Option<super::files_watch::ProjectWatcher>,
    /// El observador no pudo arrancar (por ejemplo, demasiados archivos vigilados en Linux):
    /// se vuelve a mirar el disco cada pocos segundos, como antes.
    pub watcher_failed: bool,
    /// Autoguardado del editor (Ajustes): guarda solo tras una pausa sin escribir.
    pub autosave: bool,
}

impl FilesView {
    /// Las pestañas en su orden: ruta y si tiene cambios sin guardar.
    pub fn tab_paths(&self) -> Vec<(&str, bool)> {
        let mut row: Vec<(&str, bool)> = self
            .parked
            .iter()
            .map(|v| (v.path.as_str(), v.unsaved()))
            .collect();
        if let Some(v) = &self.viewer {
            row.insert(self.at.min(row.len()), (v.path.as_str(), v.unsaved()));
        }
        row
    }

    /// La activa vuelve a su sitio en la fila: `parked` queda con todas las pestañas.
    fn park(&mut self) {
        if let Some(mut v) = self.viewer.take() {
            // El aviso de cerrar era de esa vez: al volver a la pestaña no sigue ahí.
            v.pending = None;
            let at = self.at.min(self.parked.len());
            self.parked.insert(at, v);
        }
    }

    /// Activa la pestaña `k` de `parked` (si existe).
    fn unpark(&mut self, k: usize) {
        if k < self.parked.len() {
            self.viewer = Some(self.parked.remove(k));
            self.at = k;
        }
    }

    /// Quita de las pestañas de fondo la de `path` (la activa sigue en su sitio).
    fn drop_parked(&mut self, path: &str) {
        if let Some(k) = self.parked.iter().position(|v| v.path == path) {
            self.parked.remove(k);
            if k < self.at {
                self.at -= 1;
            }
        }
    }

    /// Cierra sin preguntar las pestañas de `rel` y de lo que haya dentro (si es una carpeta):
    /// ya no están en disco. Si era la activa, queda la vecina.
    pub(super) fn drop_under(&mut self, rel: &str) {
        let inside = |p: &str| p == rel || p.strip_prefix(rel).is_some_and(|r| r.starts_with('/'));
        let gone: Vec<String> = self
            .parked
            .iter()
            .filter(|v| inside(&v.path))
            .map(|v| v.path.clone())
            .collect();
        for path in gone {
            self.drop_parked(&path);
        }
        if self.viewer.as_ref().is_some_and(|v| inside(&v.path)) {
            self.viewer = None;
            let k = self.at.min(self.parked.len().saturating_sub(1));
            self.unpark(k);
        }
    }
}

/// Lo nuevo que se está nombrando: dónde va, si es carpeta y el nombre escrito hasta ahora.
pub struct NewItem {
    pub parent: String,
    pub is_dir: bool,
    pub name: String,
    /// Falta darle el foco a la casilla (solo el primer fotograma).
    pub focus: bool,
}

/// Lo que se está renombrando: la ruta, el nombre escrito hasta ahora y si falta dar el foco.
pub struct Renaming {
    pub path: String,
    pub name: String,
    pub focus: bool,
}

/// Cómo se ve el archivo abierto.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewMode {
    Edit,
    Diff,
}

/// El cuadro con el detalle de un cambio, abierto al hacer clic en el margen.
#[derive(Default)]
pub struct Peek {
    /// Primera línea del bloque abierto.
    pub first: Option<usize>,
    /// Hay que llevar el editor hasta ese bloque (al saltar al anterior o al siguiente).
    pub goto: bool,
}

/// La búsqueda dentro del archivo (⌘F): lo que se busca y por cuál coincidencia va.
#[derive(Default)]
pub struct Find {
    pub query: String,
    pub current: usize,
    /// Coincidencias (rangos en caracteres) y la huella del texto y la búsqueda que las dio.
    pub matches: Vec<(usize, usize)>,
    pub key: u64,
    /// Pedir el foco del cuadro (al abrir con ⌘F).
    pub focus: bool,
    /// Llevar la vista hasta la coincidencia actual.
    pub jump: bool,
}

/// Un archivo abierto: su texto editable, o una imagen, o el motivo de no poder mostrarlo.
pub struct Viewer {
    pub path: String,
    /// Texto en edición y el último guardado (para saber si hay cambios sin guardar).
    pub content: String,
    pub saved: String,
    pub image: Option<egui::TextureHandle>,
    /// Por qué no se puede mostrar (binario, grande…).
    pub message: Option<String>,
    pub mode: ViewMode,
    pub diff: String,
    /// Marcas del margen del editor (líneas añadidas, cambiadas o quitadas respecto al commit).
    pub marks: Vec<forge_core::files::GutterMark>,
    /// Huella del texto con el que se calcularon las marcas en vivo (0 = las del disco) y cuándo.
    pub marks_live: (u64, Option<std::time::Instant>),
    /// Bloque de cambio abierto bajo el margen (por su primera línea).
    pub peek: Peek,
    /// Comentarios sobre líneas del diff: (índice de la línea, la línea con su bloque, el
    /// comentario). Se envían al agente; si el diff se regenera, se descartan.
    pub comments: Vec<(usize, String, String)>,
    /// Comentario que se está escribiendo: (índice de línea del diff, texto).
    pub draft: Option<(usize, String)>,
    /// Texto coloreado la última vez (huella del texto, secciones): no se recalcula cada fotograma.
    pub highlight: Option<(u64, Arc<egui::Galley>)>,
    /// Otro archivo (o cerrar, con `None`) que espera a decidir qué hacer con lo sin guardar.
    pub pending: Option<Option<String>>,
    /// Última modificación del archivo cuando se abrió o guardó: si cambia por fuera (un agente
    /// lo ha editado), guardar no lo pisa sin avisar.
    pub modified: Option<std::time::SystemTime>,
    /// Autoguardado: huella del texto que se vio la última vez y desde cuándo, y la huella que
    /// ya se intentó guardar (si falla, no se reintenta hasta que el texto cambie).
    pub auto: (u64, Option<std::time::Instant>, u64),
    /// Búsqueda abierta en el editor (⌘F).
    pub find: Option<Find>,
}

impl Viewer {
    pub(super) fn is_text(&self) -> bool {
        self.image.is_none() && self.message.is_none()
    }

    pub(super) fn unsaved(&self) -> bool {
        self.is_text() && self.content != self.saved
    }
}

// Colores del explorador: los de la barra lateral de VS Code (tema oscuro), suaves y planos.
const EXPLORER_BG: Color32 = Color32::from_rgb(0x18, 0x18, 0x18);
const ROW_TEXT: Color32 = Color32::from_rgb(0xcc, 0xcc, 0xcc);
const ROW_DIMMED: Color32 = Color32::from_rgb(0x7f, 0x7f, 0x7f);
const ROW_SELECTED: Color32 = Color32::from_rgb(0x37, 0x37, 0x3d);
const ROW_HOVER: Color32 = Color32::from_rgb(0x2a, 0x2d, 0x2e);
const ROW_GUIDE: Color32 = Color32::from_rgb(0x40, 0x40, 0x40);
const FOLDER_ICON: Color32 = Color32::from_rgb(0x90, 0xa4, 0xae);
/// Alto de cada fila del árbol y sangría a su izquierda.
const ROW_HEIGHT: f32 = 22.0;
const ROW_INSET: f32 = 10.0;
/// Por debajo de este ancho el árbol usa una sangría más corta, para que quepan los nombres.
const COMPACT_TREE: f32 = 320.0;

/// Lo que se desplaza cada nivel del árbol: menos cuando el cajón está estrecho.
pub(super) fn level_indent(width: f32) -> f32 {
    if width < COMPACT_TREE { 8.0 } else { 14.0 }
}

/// Letra y color del estado de un archivo (`git status`), con los tonos de VS Code.
fn badge(code: char) -> (char, Color32) {
    match code {
        'M' => ('M', Color32::from_rgb(0xe2, 0xc0, 0x8d)),
        'A' => ('A', Color32::from_rgb(0x81, 0xb8, 0x8b)),
        'D' => ('D', Color32::from_rgb(0xc7, 0x4e, 0x39)),
        'R' | 'C' => ('R', Color32::from_rgb(0x73, 0xc9, 0x91)),
        '?' => ('U', Color32::from_rgb(0x73, 0xc9, 0x91)),
        'U' => ('!', Color32::from_rgb(0xe4, 0x67, 0x6b)),
        c => (c, theme::TEXT_3),
    }
}

/// Estado que se muestra de un archivo: el del árbol de trabajo y, si no hay, el del índice.
fn change_code(f: &forge_core::git::FileChange) -> char {
    if f.unstaged != ' ' {
        f.unstaged
    } else {
        f.staged
    }
}

/// El cambio que da color a una carpeta: el más importante de lo que hay dentro, a cualquier
/// profundidad (conflicto, borrado, modificado, renombrado, añadido, nuevo).
fn folder_code(changes: &HashMap<String, char>, dir: &str) -> Option<char> {
    const ORDER: [char; 6] = ['U', 'D', 'M', 'R', 'A', '?'];
    let rank = |c: char| ORDER.iter().position(|o| *o == c).unwrap_or(ORDER.len());
    changes
        .iter()
        .filter(|(p, _)| p.strip_prefix(dir).is_some_and(|r| r.starts_with('/')))
        .map(|(_, c)| *c)
        .min_by_key(|c| rank(*c))
}

/// Une una carpeta y un nombre en una ruta relativa («» es la raíz).
fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

impl App {
    /// Relee el árbol del proyecto activo cada pocos segundos (en otro hilo).
    pub(super) fn files_tick(&mut self, ctx: &egui::Context) {
        let Some(i) = self.active else { return };
        let root = self.workspaces[i].project.path.clone();
        // Solo el proyecto activo se observa: los demás sueltan el suyo.
        for (n, w) in self.workspaces.iter_mut().enumerate() {
            if n != i {
                w.files.watcher = None;
                w.files.watcher_failed = false;
            }
        }
        let files = &mut self.workspaces[i].files;
        // Un observador del disco avisa de lo que cambia (un agente, un commit): el árbol se
        // recarga y el archivo abierto se vuelve a leer, sin preguntar cada poco tiempo.
        if files.open || files.viewer.is_some() {
            if files.watcher.is_none() && !files.watcher_failed {
                files.watcher = super::files_watch::ProjectWatcher::start(&root, ctx);
                files.watcher_failed = files.watcher.is_none();
                files.dirty = true;
            }
        } else {
            files.watcher = None;
            files.watcher_failed = false;
        }
        // Sin observador, el archivo abierto se mira junto con el árbol.
        if files.watcher_failed
            && files
                .loaded
                .is_none_or(|t| t.elapsed() > Duration::from_secs(3))
            && let Some(v) = files.viewer.as_mut().filter(|v| v.is_text())
        {
            follow_disk(&root, v);
        }
        if let Some(changes) = files.watcher.as_ref().and_then(|w| w.take()) {
            files.dirty = true;
            if let Some(w) = files.watcher.as_ref()
                && let Some(v) = files.viewer.as_mut().filter(|v| v.is_text())
                && changes.touches(&w.root().join(&v.path))
            {
                follow_disk(&root, v);
            }
        }
        if let Some(rx) = &files.loading
            && let Ok((listing, changes, all, ignored)) = rx.try_recv()
        {
            files.loading = None;
            files.loaded = Some(Instant::now());
            files.listing = listing;
            files.ignored = ignored;
            let before = std::mem::replace(&mut files.changes, changes);
            // Si cambió el estado de Git del archivo abierto (un commit, un descarte), sus
            // marcas del margen se calculan de nuevo.
            if let Some(v) = files
                .viewer
                .as_mut()
                .filter(|v| v.is_text() && v.content == v.saved)
                && before.get(&v.path) != files.changes.get(&v.path)
            {
                v.marks = gutter(&root, Path::new(&v.path));
                v.marks_live = (0, None);
            }
            if let Some(all) = all {
                files.all = all;
            }
        }
        let stale = files.dirty
            || files
                .loaded
                // Con observador, solo un respaldo lento por si se perdiera algún aviso.
                .is_none_or(|t| {
                    t.elapsed() > Duration::from_secs(if files.watcher_failed { 3 } else { 30 })
                });
        if !files.open || files.loading.is_some() || !stale {
            return;
        }
        files.dirty = false;
        let poll = if files.watcher_failed { 3 } else { 30 };
        let want_all = !files.search.trim().is_empty();
        let mut dirs: Vec<String> = files.expanded.iter().cloned().collect();
        dirs.push(String::new());
        let (tx, rx) = channel();
        let (root, repaint) = (self.workspaces[i].project.path.clone(), ctx.clone());
        std::thread::spawn(move || {
            let listing: HashMap<String, Vec<Entry>> = dirs
                .into_iter()
                // Una carpeta que ya no existe simplemente no sale en el árbol.
                .filter_map(|d| {
                    forge_core::files::list_dir(&root, Path::new(&d))
                        .ok()
                        .map(|entries| (d, entries))
                })
                .collect();
            let changes = forge_core::git::status(&root)
                .map(|s| {
                    s.files
                        .iter()
                        .map(|f| (f.path.clone(), change_code(f)))
                        .collect()
                })
                .unwrap_or_default();
            let all = want_all.then(|| forge_core::files::project_files(&root));
            let paths: Vec<String> = listing
                .iter()
                .flat_map(|(d, entries)| entries.iter().map(move |e| join(d, &e.name)))
                .collect();
            let ignored = forge_core::git::ignored(&root, &paths);
            let _ = tx.send((listing, changes, all, ignored));
            repaint.request_repaint();
        });
        self.workspaces[i].files.loading = Some(rx);
        ctx.request_repaint_after(Duration::from_secs(poll));
    }

    pub(super) fn files_ui(
        ws: &mut Workspace,
        ui: &mut egui::Ui,
        rect: Rect,
        cmds: &mut Vec<UiCmd>,
    ) {
        ui.painter().rect_filled(rect, 0.0, EXPLORER_BG);
        ui.painter().vline(
            rect.min.x + 0.5,
            rect.y_range(),
            egui::Stroke::new(1.0, theme::SEPARATOR),
        );
        let mut ui =
            ui.new_child(egui::UiBuilder::new().max_rect(rect.shrink2(Vec2::new(16.0, 14.0))));
        ui.spacing_mut().item_spacing.y = 6.0;
        let files = &mut ws.files;
        let project_name = ws.project.name().to_uppercase();
        ui.horizontal(|ui| {
            ui.label(RichText::new(tr!("Archivos")).size(12.0).color(ROW_TEXT));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::icon_button(ui, icon::X, tr!("Cerrar")).clicked() {
                    cmds.push(UiCmd::ToggleFiles);
                }
                if theme::icon_button(ui, icon::FOLDER_SIMPLE_PLUS, tr!("Nueva carpeta")).clicked()
                {
                    cmds.push(UiCmd::FilesNewItem(String::new(), true));
                }
                if theme::icon_button(ui, icon::FILE_PLUS, tr!("Nuevo archivo")).clicked() {
                    cmds.push(UiCmd::FilesNewItem(String::new(), false));
                }
            });
        });
        // La raíz del proyecto, como en VS Code: su nombre en mayúsculas bajo el título.
        ui.horizontal(|ui| {
            ui.label(RichText::new(icon::CARET_DOWN).size(10.0).color(ROW_TEXT));
            ui.label(
                RichText::new(project_name)
                    .size(11.0)
                    .color(ROW_TEXT)
                    .strong(),
            );
        });
        if let Some(e) = &files.error {
            ui.label(RichText::new(e).size(12.0).color(theme::RED));
        }
        if let Some(path) = files.confirm_trash.clone() {
            ui.group(|ui| {
                ui.label(
                    RichText::new(tr!("¿Mandar «{p0}» a la papelera?", p0 = path.as_str()))
                        .size(12.5),
                );
                ui.label(
                    RichText::new(tr!("Podrás recuperarlo desde la papelera."))
                        .size(11.0)
                        .color(theme::TEXT_3),
                );
                ui.checkbox(&mut files.no_ask, tr!("No volver a preguntar"));
                ui.horizontal(|ui| {
                    if theme::secondary(ui, tr!("Cancelar")).clicked() {
                        files.confirm_trash = None;
                    }
                    if theme::primary(ui, format!("{}  {}", icon::TRASH, tr!("A la papelera")))
                        .clicked()
                    {
                        cmds.push(UiCmd::FilesTrash(path.clone(), files.no_ask));
                    }
                });
            });
        }
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(icon::MAGNIFYING_GLASS)
                    .size(14.0)
                    .color(theme::TEXT_3),
            );
            ui.add(
                egui::TextEdit::singleline(&mut files.search)
                    .hint_text(tr!("Buscar archivos…"))
                    .desired_width(f32::INFINITY),
            );
        });
        let searching = !files.search.trim().is_empty();
        // Al buscar se ve otra lista: lo que se estaba nombrando se deja.
        let mut draft = files.new_item.take().filter(|_| !searching);
        let mut renaming = files.renaming.take().filter(|_| !searching);
        // El árbol ocupa todo el ancho del panel: la banda de selección toca los bordes.
        let tree = Rect::from_min_max(egui::pos2(rect.min.x + 1.0, ui.cursor().min.y), rect.max);
        let mut tree_ui = ui.new_child(egui::UiBuilder::new().max_rect(tree));
        egui::ScrollArea::vertical()
            .id_salt("file-tree")
            .auto_shrink([false, false])
            .show(&mut tree_ui, |ui| {
                ui.spacing_mut().item_spacing.y = 1.0;
                if searching {
                    let found = search_files(&files.all, &files.search);
                    if found.is_empty() {
                        ui.label(RichText::new(tr!("Sin resultados")).color(theme::TEXT_3));
                    }
                    for path in found {
                        let name = path.rsplit('/').next().unwrap_or(path);
                        let dir = path.strip_suffix(name).unwrap_or("").trim_end_matches('/');
                        let code = files.changes.get(path).copied();
                        let selected = files.viewer.as_ref().is_some_and(|v| v.path == *path);
                        let ignored = files.ignored.contains(path.as_str());
                        Self::file_row(
                            ui, path, name, dir, false, false, 0, code, None, selected, ignored,
                            cmds,
                        );
                    }
                } else {
                    Self::file_rows(files, &mut draft, &mut renaming, ui, "", 0, cmds);
                }
            });
        files.new_item = draft;
        files.renaming = renaming;
    }

    /// Reparte el espacio con un archivo abierto: el archivo arriba y las terminales abajo, o
    /// solo el archivo con una barra para volver a las terminales (⌘J). Devuelve el rectángulo
    /// del archivo y el de las terminales (`None`: escondidas).
    pub(super) fn editor_split(
        ws: &mut Workspace,
        ui: &mut egui::Ui,
        rest: Rect,
        cmds: &mut Vec<UiCmd>,
    ) -> (Rect, Option<Rect>) {
        if ws.files.terminal_hidden {
            let (viewer, bar) = rest.split_top_bottom_at_y(rest.max.y - HIDDEN_BAR);
            ui.painter().rect_filled(bar, 0.0, theme::SIDEBAR);
            ui.painter().hline(
                bar.x_range(),
                bar.min.y,
                egui::Stroke::new(1.0, theme::SEPARATOR),
            );
            let response = ui
                .interact(bar, egui::Id::new("show-terminal"), Sense::click())
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            ui.painter().text(
                egui::pos2(bar.min.x + 16.0, bar.center().y),
                egui::Align2::LEFT_CENTER,
                format!(
                    "{}  {}  {}",
                    icon::TERMINAL_WINDOW,
                    tr!("Mostrar terminal"),
                    forge_core::i18n::keys("⌘J")
                ),
                FontId::proportional(12.5),
                if response.hovered() {
                    theme::TEXT
                } else {
                    theme::TEXT_3
                },
            );
            response.widget_info(|| {
                egui::WidgetInfo::labeled(egui::WidgetType::Button, true, tr!("Mostrar terminal"))
            });
            if response.clicked() {
                cmds.push(UiCmd::ToggleTerminal);
            }
            return (viewer, None);
        }
        let y = Self::editor_y(rest, ws.files.split);
        let (viewer, terminals) = rest.split_top_bottom_at_y(y);
        (viewer, Some(terminals))
    }

    /// Dónde acaba el archivo y empiezan las terminales: a cada uno le quedan al menos 120 px.
    fn editor_y(rest: Rect, split: f32) -> f32 {
        let ratio = if split > 0.0 { split } else { 0.62 };
        let low = rest.min.y + 120.0;
        let high = (rest.max.y - 120.0).max(low);
        (rest.min.y + rest.height() * ratio).clamp(low, high)
    }

    /// El divisor arrastrable entre el archivo y las terminales.
    pub(super) fn editor_divider(ws: &mut Workspace, ui: &mut egui::Ui, rest: Rect) {
        let y = Self::editor_y(rest, ws.files.split);
        let grab = Rect::from_min_max(
            egui::pos2(rest.min.x, y - 3.0),
            egui::pos2(rest.max.x, y + 3.0),
        );
        let response = ui.interact(grab, egui::Id::new("editor-divider"), Sense::drag());
        if response.hovered() || response.dragged() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeVertical);
        }
        if let Some(pos) = response
            .interact_pointer_pos()
            .filter(|_| response.dragged())
        {
            ws.files.split = ((pos.y - rest.min.y) / rest.height()).clamp(0.15, 0.9);
        }
        let color = if response.hovered() || response.dragged() {
            theme::ACCENT
        } else {
            theme::SEPARATOR
        };
        ui.painter()
            .hline(rest.x_range(), y, egui::Stroke::new(1.0, color));
    }

    /// El archivo abierto: editor o cambios, a la izquierda del árbol.
    pub(super) fn files_viewer_ui(
        ws: &mut Workspace,
        ui: &mut egui::Ui,
        rect: Rect,
        cmds: &mut Vec<UiCmd>,
    ) {
        ui.painter().rect_filled(rect, 0.0, theme::BG);
        ui.painter().vline(
            rect.min.x + 0.5,
            rect.y_range(),
            egui::Stroke::new(1.0, theme::SEPARATOR),
        );
        if ws.files.viewer.is_none() {
            return;
        }
        let mut ui =
            ui.new_child(egui::UiBuilder::new().max_rect(rect.shrink2(Vec2::new(16.0, 14.0))));
        ui.spacing_mut().item_spacing.y = 8.0;
        tab_row(&mut ui, &ws.files, cmds);
        let Some(v) = ws.files.viewer.as_mut() else {
            return;
        };
        let name = v.path.rsplit('/').next().unwrap_or(&v.path).to_string();
        let unsaved = v.unsaved();
        ui.horizontal(|ui| {
            ui.label(RichText::new(name).size(14.0).color(theme::TEXT).strong())
                .on_hover_text(&v.path);
            if unsaved {
                // Como VS Code: un punto junto al nombre mientras hay cambios sin guardar.
                ui.label(RichText::new("●").size(12.0).color(theme::YELLOW))
                    .on_hover_text(tr!("Cambios sin guardar (⌘S)"));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::icon_button(ui, icon::X, tr!("Cerrar archivo")).clicked() {
                    cmds.push(UiCmd::FilesCloseViewer);
                }
                if theme::icon_button(ui, icon::TERMINAL_WINDOW, tr!("Ocultar terminal (⌘J)"))
                    .clicked()
                {
                    cmds.push(UiCmd::ToggleTerminal);
                }
                // «Cambios» enseña el diff; otro clic vuelve al editor.
                let diff = v.mode == ViewMode::Diff;
                if v.is_text() && ui.selectable_label(diff, tr!("Cambios")).clicked() {
                    let next = if diff { ViewMode::Edit } else { ViewMode::Diff };
                    cmds.push(UiCmd::FilesMode(next));
                }
            });
        });
        if unsaved
            && ui
                .ctx()
                .input(|i| i.modifiers.command && i.key_pressed(Key::S))
        {
            cmds.push(UiCmd::FilesSave);
        }
        if v.is_text() && v.mode == ViewMode::Edit {
            live_marks(v, &ws.project.path, ui.ctx());
            if ws.files.autosave {
                autosave_tick(v, ui.ctx(), cmds);
            }
        }
        if v.is_text() && v.mode == ViewMode::Edit && v.find.is_some() {
            find_bar(&mut ui, v);
        }
        if v.pending.is_some() {
            ui.group(|ui| {
                ui.label(RichText::new(tr!("Hay cambios sin guardar.")).size(12.5));
                ui.horizontal(|ui| {
                    if theme::secondary(ui, tr!("Seguir editando")).clicked() {
                        cmds.push(UiCmd::FilesKeepEditing);
                    }
                    if theme::primary(ui, tr!("Descartar cambios")).clicked() {
                        cmds.push(UiCmd::FilesDiscard);
                    }
                });
            });
        }
        // Cada archivo con su propio desplazamiento.
        egui::ScrollArea::both()
            .id_salt(("file-viewer", &v.path))
            .auto_shrink([false, false])
            .show(&mut ui, |ui| {
                if let Some(why) = &v.message {
                    ui.label(RichText::new(why).color(theme::TEXT_3));
                } else if let Some(tex) = &v.image {
                    let width = ui.available_width().min(tex.size_vec2().x);
                    let scale = width / tex.size_vec2().x;
                    ui.image((tex.id(), tex.size_vec2() * scale));
                } else {
                    match v.mode {
                        ViewMode::Edit => {
                            let Viewer {
                                content,
                                path,
                                highlight,
                                marks,
                                peek,
                                find,
                                ..
                            } = v;
                            code_editor(ui, content, path, highlight, marks, peek, find);
                        }
                        ViewMode::Diff => {
                            let Viewer {
                                diff,
                                comments,
                                draft,
                                ..
                            } = v;
                            diff_lines(ui, diff, comments, draft, cmds);
                        }
                    }
                }
            });
    }

    /// Las filas de una carpeta; las subcarpetas abiertas se dibujan debajo de la suya.
    fn file_rows(
        files: &FilesView,
        draft: &mut Option<NewItem>,
        renaming: &mut Option<Renaming>,
        ui: &mut egui::Ui,
        dir: &str,
        depth: usize,
        cmds: &mut Vec<UiCmd>,
    ) {
        if draft.as_ref().is_some_and(|d| d.parent == dir) {
            Self::new_item_row(ui, draft, depth, cmds);
        }
        let Some(entries) = files.listing.get(dir) else {
            return;
        };
        for entry in entries {
            let path = join(dir, &entry.name);
            let open = entry.is_dir && files.expanded.contains(&path);
            let code = files.changes.get(&path).copied();
            // Una carpeta se marca si algo dentro ha cambiado.
            let inside = if entry.is_dir {
                folder_code(&files.changes, &path)
            } else {
                None
            };
            if let Some(r) = renaming.as_mut().filter(|r| r.path == path) {
                Self::rename_row(ui, r, entry.is_dir, depth, cmds);
            } else {
                Self::file_row(
                    ui,
                    &path,
                    &entry.name,
                    "",
                    entry.is_dir,
                    open,
                    depth,
                    code,
                    inside,
                    files
                        .viewer
                        .as_ref()
                        .is_some_and(|v| !entry.is_dir && v.path == path),
                    files.ignored.contains(&path),
                    cmds,
                );
            }
            if open {
                Self::file_rows(files, draft, renaming, ui, &path, depth + 1, cmds);
            }
        }
    }

    /// Una casilla de nombre en el árbol: `Some(true)` con Intro (aceptar), `Some(false)` con Esc
    /// o al salir de ella (cancelar).
    fn name_edit(
        ui: &mut egui::Ui,
        glyph: &str,
        hint: &str,
        name: &mut String,
        focus: &mut bool,
        depth: usize,
    ) -> Option<bool> {
        let mut done = None;
        ui.horizontal(|ui| {
            ui.add_space(ROW_INSET + depth as f32 * 14.0 + 14.0);
            ui.label(RichText::new(glyph).size(14.0).color(theme::TEXT_3));
            let edit = ui.add(
                egui::TextEdit::singleline(name)
                    .hint_text(hint)
                    .desired_width(f32::INFINITY),
            );
            if *focus {
                edit.request_focus();
                *focus = false;
            }
            // Intro y Esc le quitan el foco a la casilla; hacer clic fuera también.
            if edit.lost_focus() {
                done = Some(ui.input(|i| i.key_pressed(Key::Enter)));
            }
        });
        done
    }

    /// La fila donde se escribe el nombre de lo nuevo: Intro lo crea, Esc o salir lo cancela.
    fn new_item_row(
        ui: &mut egui::Ui,
        draft: &mut Option<NewItem>,
        depth: usize,
        cmds: &mut Vec<UiCmd>,
    ) {
        let Some(item) = draft.as_mut() else { return };
        let (glyph, hint) = if item.is_dir {
            (icon::FOLDER_SIMPLE_PLUS, tr!("Nombre de la carpeta"))
        } else {
            (icon::FILE_PLUS, tr!("Nombre del archivo"))
        };
        match Self::name_edit(ui, glyph, hint, &mut item.name, &mut item.focus, depth) {
            Some(true) => cmds.push(UiCmd::FilesCreate(
                item.parent.clone(),
                item.is_dir,
                item.name.clone(),
            )),
            Some(false) => cmds.push(UiCmd::FilesCancelNew),
            None => {}
        }
    }

    /// La fila de un elemento cuyo nombre se está cambiando.
    fn rename_row(
        ui: &mut egui::Ui,
        renaming: &mut Renaming,
        is_dir: bool,
        depth: usize,
        cmds: &mut Vec<UiCmd>,
    ) {
        let glyph = if is_dir { icon::FOLDER } else { icon::FILE };
        let hint = tr!("Nombre nuevo");
        let r = renaming;
        match Self::name_edit(ui, glyph, hint, &mut r.name, &mut r.focus, depth) {
            Some(true) => cmds.push(UiCmd::FilesRename(r.path.clone(), r.name.clone())),
            Some(false) => cmds.push(UiCmd::FilesCancelRename),
            None => {}
        }
    }

    /// Una fila del árbol: ancha, con resalte y manita al pasar, y su menú con el clic derecho.
    /// `dir` solo se muestra (en gris) en los resultados de la búsqueda.
    #[allow(clippy::too_many_arguments)]
    fn file_row(
        ui: &mut egui::Ui,
        path: &str,
        name: &str,
        dir: &str,
        is_dir: bool,
        open: bool,
        depth: usize,
        code: Option<char>,
        inside: Option<char>,
        selected: bool,
        ignored: bool,
        cmds: &mut Vec<UiCmd>,
    ) {
        let (rect, response) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), ROW_HEIGHT), Sense::click());
        let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
        // Las filas se pintan a mano: sin esto no tendrían nombre para los lectores de pantalla.
        response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, name));
        let painter = ui.painter().clone();
        // El archivo abierto: banda de ancho completo; al pasar el cursor, una más tenue.
        if selected {
            painter.rect_filled(rect, 0.0, ROW_SELECTED);
        } else if response.hovered() {
            painter.rect_filled(rect, 0.0, ROW_HOVER);
        }
        let step = level_indent(rect.width());
        let level_pad = step / 2.0;
        // Guías verticales de la sangría, como en VS Code.
        for d in 0..depth {
            let gx = rect.min.x + ROW_INSET + d as f32 * step + level_pad;
            painter.vline(gx, rect.y_range(), egui::Stroke::new(1.0, ROW_GUIDE));
        }
        let (letter, color) = code.map_or(('\0', theme::TEXT), badge);
        let mut x = rect.min.x + ROW_INSET + depth as f32 * step;
        let mid = rect.center().y;
        if is_dir {
            let caret = if open {
                icon::CARET_DOWN
            } else {
                icon::CARET_RIGHT
            };
            painter.text(
                egui::pos2(x, mid),
                egui::Align2::LEFT_CENTER,
                caret,
                FontId::proportional(10.0),
                ROW_TEXT,
            );
        }
        x += 14.0;
        let (glyph, glyph_color) = if is_dir {
            (
                if open {
                    icon::FOLDER_OPEN
                } else {
                    icon::FOLDER
                },
                FOLDER_ICON,
            )
        } else {
            file_glyph(name)
        };
        // Lo que Git ignora (dependencias, compilación) se ve atenuado, icono incluido.
        let glyph_color = if ignored {
            glyph_color.gamma_multiply(0.5)
        } else {
            glyph_color
        };
        painter.text(
            egui::pos2(x, mid),
            egui::Align2::LEFT_CENTER,
            glyph,
            FontId::proportional(14.0),
            glyph_color,
        );
        x += 24.0;
        let right = rect.max.x
            - if code.is_some() || inside.is_some() {
                20.0
            } else {
                4.0
            };
        let name_color = if code.is_some() {
            color
        } else if let Some(c) = inside {
            badge(c).1
        } else if ignored {
            ROW_DIMMED
        } else {
            ROW_TEXT
        };
        let clip = Rect::from_min_max(egui::pos2(x, rect.min.y), egui::pos2(right, rect.max.y));
        let painter = ui.painter().with_clip_rect(clip);
        // Si no cabe, el nombre acaba en «…» y el nombre entero sale al pasar el ratón.
        let font = FontId::proportional(13.0);
        let full = painter
            .layout_no_wrap(name.to_string(), font.clone(), name_color)
            .size()
            .x;
        let room = (right - x).max(0.0);
        let galley = if full > room {
            let mut job =
                egui::text::LayoutJob::simple_singleline(name.to_string(), font, name_color);
            job.wrap.max_width = room;
            job.wrap.max_rows = 1;
            job.wrap.break_anywhere = true;
            job.wrap.overflow_character = Some('…');
            response.clone().on_hover_text(name);
            ui.ctx().fonts_mut(|f| f.layout_job(job))
        } else {
            painter.layout_no_wrap(name.to_string(), font, name_color)
        };
        let size = galley.size();
        painter.galley(egui::pos2(x, mid - size.y / 2.0), galley, name_color);
        let shown = Rect::from_min_size(egui::pos2(x, mid - size.y / 2.0), size);
        if !dir.is_empty() {
            painter.text(
                egui::pos2(shown.max.x + 8.0, mid),
                egui::Align2::LEFT_CENTER,
                dir,
                FontId::proportional(11.0),
                theme::TEXT_4,
            );
        }
        if code.is_some() {
            ui.painter().text(
                egui::pos2(rect.max.x - 8.0, mid),
                egui::Align2::RIGHT_CENTER,
                letter,
                FontId::monospace(12.0),
                color,
            );
        } else if inside.is_some() {
            ui.painter()
                .circle_filled(egui::pos2(rect.max.x - 12.0, mid), 2.5, theme::TEXT_3);
        }
        if response.clicked() {
            cmds.push(if is_dir {
                UiCmd::FilesToggleDir(path.to_string())
            } else {
                UiCmd::FilesOpen(path.to_string())
            });
        }
        response.context_menu(|ui| {
            ui.set_min_width(200.0);
            if !is_dir && ui.button(tr!("Abrir")).clicked() {
                cmds.push(UiCmd::FilesOpen(path.to_string()));
                ui.close();
            }
            if ui.button(tr!("Copiar ruta")).clicked() {
                ui.ctx().copy_text(path.to_string());
                ui.close();
            }
            if ui.button(tr!("Mostrar en el Finder")).clicked() {
                cmds.push(UiCmd::FilesReveal(path.to_string()));
                ui.close();
            }
            // Lo nuevo va dentro de la carpeta, o junto al archivo.
            let parent = if is_dir {
                path.to_string()
            } else {
                path.rsplit_once('/').map_or("", |(d, _)| d).to_string()
            };
            if ui.button(tr!("Abrir en terminal")).clicked() {
                cmds.push(UiCmd::FilesOpenTerminal(path.to_string()));
                ui.close();
            }
            ui.separator();
            if ui.button(tr!("Renombrar")).clicked() {
                cmds.push(UiCmd::FilesRenameStart(path.to_string()));
                ui.close();
            }
            if ui.button(tr!("Nuevo archivo")).clicked() {
                cmds.push(UiCmd::FilesNewItem(parent.clone(), false));
                ui.close();
            }
            if ui.button(tr!("Nueva carpeta")).clicked() {
                cmds.push(UiCmd::FilesNewItem(parent, true));
                ui.close();
            }
            ui.separator();
            let trash = RichText::new(format!("{}  {}", icon::TRASH, tr!("A la papelera")))
                .color(theme::RED);
            if ui.button(trash).clicked() {
                cmds.push(UiCmd::FilesTrashAsk(path.to_string()));
                ui.close();
            }
        });
    }

    /// Acciones del panel de archivos.
    pub(super) fn apply_files(&mut self, ctx: &egui::Context, cmd: UiCmd) {
        let Some(i) = self.active else { return };
        let no_ask = self
            .store
            .as_ref()
            .and_then(|s| s.setting(TRASH_NO_ASK).ok().flatten())
            .is_some_and(|v| v == "1");
        let ws = &mut self.workspaces[i];
        ws.files.dirty = true;
        ws.files.error = None;
        match cmd {
            UiCmd::FilesToggleDir(dir) => {
                if !ws.files.expanded.remove(&dir) {
                    ws.files.expanded.insert(dir);
                }
            }
            UiCmd::FilesTrashAsk(path) if no_ask => self.trash_path(i, &path),
            UiCmd::FilesTrashAsk(path) => {
                ws.files.no_ask = false;
                ws.files.confirm_trash = Some(path);
            }
            UiCmd::FilesTrash(path, remember) => {
                if remember && let Some(store) = self.store.as_ref() {
                    let _ = store.set_setting(TRASH_NO_ASK, "1");
                }
                self.trash_path(i, &path);
            }
            UiCmd::FilesOpen(path) => {
                // Desde la paleta el panel puede estar cerrado: se abre para ver el archivo.
                if !ws.files.open {
                    ws.files.open = true;
                    ws.guard.open = false;
                    ws.memory.open = false;
                    ws.ideas.open = false;
                    ws.git.open = false;
                }
                Self::open_file(ctx, ws, Some(path), false)
            }
            UiCmd::ToggleTerminal => ws.files.terminal_hidden = !ws.files.terminal_hidden,
            UiCmd::FilesReveal(path) => {
                if let Err(e) = forge_core::files::reveal(&ws.project.path, Path::new(&path)) {
                    ws.files.error = Some(e);
                }
            }
            UiCmd::FilesOpenTerminal(path) => {
                // Solo dentro del proyecto: una ruta que se sale (`..`, enlaces) no abre nada.
                let root = forge_core::canonical(&ws.project.root());
                // `canonicalize` resuelve `..` y enlaces; si no existe, falla y no se abre nada.
                // En Windows trae el prefijo `\\?\`; se quita como en `root` para poder comparar.
                let target = std::fs::canonicalize(root.join(&path)).ok().map(|t| {
                    t.to_str()
                        .and_then(forge_core::strip_verbatim)
                        .map_or(t, std::path::PathBuf::from)
                });
                let folder = target.and_then(|t| {
                    if t.is_dir() {
                        Some(t)
                    } else {
                        t.parent().map(Path::to_path_buf)
                    }
                });
                if let Some(folder) = folder.filter(|f| f.starts_with(&root)) {
                    ws.new_tab_in(ctx, folder);
                }
            }
            UiCmd::FilesNewItem(parent, is_dir) => {
                ws.files.expanded.insert(parent.clone());
                ws.files.new_item = Some(NewItem {
                    parent,
                    is_dir,
                    name: String::new(),
                    focus: true,
                });
            }
            UiCmd::FilesCreate(parent, is_dir, name) => {
                let root = ws.project.path.clone();
                match forge_core::files::create(&root, Path::new(&parent), &name, is_dir) {
                    Ok(rel) => {
                        ws.files.new_item = None;
                        if is_dir {
                            ws.files.expanded.insert(rel);
                        } else {
                            Self::open_file(ctx, ws, Some(rel), false);
                        }
                    }
                    // Se sigue nombrando: el aviso sale arriba y el nombre se puede corregir.
                    Err(e) => {
                        ws.files.error = Some(e);
                        if let Some(item) = ws.files.new_item.as_mut() {
                            item.focus = true;
                        }
                    }
                }
            }
            UiCmd::FilesCancelNew => ws.files.new_item = None,
            UiCmd::FilesRenameStart(path) => {
                // Con una búsqueda activa el árbol no se ve: se limpia y se abren las carpetas
                // hasta la fila para que la casilla salga en su sitio.
                ws.files.search.clear();
                let mut dir = String::new();
                for part in path.split('/').take(path.matches('/').count()) {
                    dir = join(&dir, part);
                    ws.files.expanded.insert(dir.clone());
                }
                let name = path.rsplit('/').next().unwrap_or(&path).to_string();
                ws.files.renaming = Some(Renaming {
                    path,
                    name,
                    focus: true,
                });
            }
            // Intro sin cambiar el nombre: no hay nada que renombrar, se cierra la casilla.
            UiCmd::FilesRename(path, name)
                if path.rsplit('/').next().is_some_and(|n| n == name.trim()) =>
            {
                ws.files.renaming = None;
            }
            UiCmd::FilesRename(path, name) => {
                let root = ws.project.path.clone();
                match forge_core::files::rename(&root, Path::new(&path), &name) {
                    Ok(new) => {
                        ws.files.renaming = None;
                        Self::moved(&mut ws.files, &root, &path, &new);
                    }
                    // Se sigue escribiendo: el aviso sale arriba y el nombre se puede corregir.
                    Err(e) => {
                        ws.files.error = Some(e);
                        if let Some(r) = ws.files.renaming.as_mut() {
                            r.focus = true;
                        }
                    }
                }
            }
            UiCmd::FilesCancelRename => ws.files.renaming = None,
            UiCmd::FilesCloseViewer => Self::open_file(ctx, ws, None, false),
            UiCmd::FilesCloseTab(path) => {
                let background = ws.files.viewer.as_ref().is_none_or(|v| v.path != path);
                let unsaved = ws
                    .files
                    .parked
                    .iter()
                    .any(|v| v.path == path && v.unsaved());
                if background && !unsaved {
                    ws.files.drop_parked(&path);
                } else {
                    // La que se cierra se enseña: si tiene cambios, se pregunta delante de ella.
                    Self::open_file(ctx, ws, Some(path), false);
                    Self::open_file(ctx, ws, None, false);
                }
            }
            UiCmd::FilesDiscard => {
                let next = ws.files.viewer.as_mut().and_then(|v| v.pending.take());
                if let Some(next) = next {
                    Self::open_file(ctx, ws, next, true);
                }
            }
            UiCmd::FilesKeepEditing => {
                if let Some(v) = ws.files.viewer.as_mut() {
                    v.pending = None;
                }
            }
            UiCmd::FilesMode(mode) => {
                let root = ws.project.path.clone();
                if let Some(v) = ws.files.viewer.as_mut() {
                    v.mode = mode;
                    // Con autoguardado, lo último escrito entra en el diff (en él no se autoguarda).
                    if mode == ViewMode::Diff && ws.files.autosave && v.unsaved() {
                        ws.files.error = save_viewer(&root, v).err();
                    }
                    if mode == ViewMode::Diff {
                        // El diff nuevo puede tener otras líneas: lo comentado ya no vale.
                        v.comments.clear();
                        v.draft = None;
                        v.diff = forge_core::files::diff(&root, Path::new(&v.path))
                            .unwrap_or_else(|e| e);
                    }
                }
            }
            UiCmd::FilesSave => {
                let root = ws.project.path.clone();
                if let Some(v) = ws.files.viewer.as_mut().filter(|v| v.is_text()) {
                    ws.files.error = save_viewer(&root, v).err();
                }
            }
            _ => {}
        }
    }

    /// Abre `next` en el visor (o lo cierra con `None`). Si lo que hay abierto tiene cambios sin
    /// guardar y no se fuerza, antes pregunta.
    // ponytail: se lee en el hilo de la interfaz (el texto tiene tope de 2 MB); el PDF tarda
    // algo más porque lo dibuja la vista rápida de macOS.
    pub(crate) fn open_file(
        ctx: &egui::Context,
        ws: &mut Workspace,
        next: Option<String>,
        force: bool,
    ) {
        let root = ws.project.path.clone();
        let Some(path) = next else {
            // Cerrar la activa: con cambios sin guardar y sin forzar, antes pregunta.
            if !force && let Some(v) = ws.files.viewer.as_mut().filter(|v| v.unsaved()) {
                v.pending = Some(None);
                return;
            }
            ws.files.viewer = None;
            // Queda la vecina: la de su derecha (que ocupa su sitio) o, si no hay, la de la izquierda.
            let k = ws.files.at.min(ws.files.parked.len().saturating_sub(1));
            ws.files.unpark(k);
            if let Some(v) = ws.files.viewer.as_mut().filter(|v| v.is_text()) {
                follow_disk(&root, v);
            }
            return;
        };
        if ws.files.viewer.as_ref().is_some_and(|v| v.path == path) {
            return;
        }
        // Lo que se deja de fondo con el autoguardado puesto se guarda ya: de fondo no corre.
        if ws.files.autosave
            && let Some(v) = ws
                .files
                .viewer
                .as_mut()
                .filter(|v| v.is_text() && v.unsaved())
            && let Err(e) = save_viewer(&root, v)
        {
            ws.files.error = Some(e);
        }
        // Si ya está abierto en otra pestaña, se va a ella (lo de disco se mira al volver).
        if ws.files.parked.iter().any(|v| v.path == path) {
            ws.files.park();
            if let Some(k) = ws.files.parked.iter().position(|v| v.path == path) {
                ws.files.unpark(k);
            }
            // De fondo no se miraba el disco ni Git: se pone al día al volver.
            if let Some(v) = ws.files.viewer.as_mut().filter(|v| v.is_text()) {
                follow_disk(&root, v);
                v.marks = gutter(&root, Path::new(&v.path));
                v.marks_live = (0, None);
            }
            return;
        }
        let rel = Path::new(&path);
        let mut viewer = Viewer {
            path: path.clone(),
            content: String::new(),
            saved: String::new(),
            image: None,
            message: None,
            mode: ViewMode::Edit,
            diff: String::new(),
            marks: Vec::new(),
            marks_live: (0, None),
            auto: (0, None, 0),
            find: None,
            peek: Peek::default(),
            comments: Vec::new(),
            draft: None,
            highlight: None,
            pending: None,
            modified: std::fs::metadata(root.join(rel))
                .and_then(|m| m.modified())
                .ok(),
        };
        let picture = |file: &Path| {
            let img = image::open(file).map_err(|e| e.to_string())?.to_rgba8();
            let size = [img.width() as usize, img.height() as usize];
            let color = egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw());
            Ok::<_, String>(ctx.load_texture(&path, color, egui::TextureOptions::LINEAR))
        };
        match forge_core::files::load(&root, rel) {
            Ok(forge_core::files::Loaded::Text(text)) => {
                viewer.saved = text.clone();
                viewer.content = text;
                viewer.marks = gutter(&root, rel);
            }
            Ok(forge_core::files::Loaded::Image) => match picture(&root.join(rel)) {
                Ok(t) => viewer.image = Some(t),
                Err(e) => viewer.message = Some(e),
            },
            #[cfg(target_os = "macos")]
            Ok(forge_core::files::Loaded::Pdf) => {
                match forge_core::files::pdf_preview(&root, rel).and_then(|png| picture(&png)) {
                    Ok(t) => viewer.image = Some(t),
                    Err(e) => viewer.message = Some(e),
                }
            }
            #[cfg(not(target_os = "macos"))]
            Ok(forge_core::files::Loaded::Pdf) => {
                viewer.message = Some("la vista previa de PDF solo está en macOS".into());
            }
            Ok(forge_core::files::Loaded::Unsupported(why)) => viewer.message = Some(why),
            Err(e) => viewer.message = Some(e),
        }
        // La nueva va a la derecha de la que estaba activa.
        if ws.files.viewer.is_some() {
            ws.files.park();
            ws.files.at += 1;
        } else {
            ws.files.at = ws.files.parked.len();
        }
        ws.files.viewer = Some(viewer);
    }

    /// `old` ahora es `new`: las carpetas abiertas y el archivo del visor siguen su nueva ruta.
    fn moved(files: &mut FilesView, root: &Path, old: &str, new: &str) {
        let remap = |p: &str| -> Option<String> {
            if p == old {
                Some(new.to_string())
            } else {
                p.strip_prefix(old)
                    .and_then(|rest| rest.strip_prefix('/'))
                    .map(|rest| format!("{new}/{rest}"))
            }
        };
        files.expanded = files
            .expanded
            .drain()
            .map(|p| remap(&p).unwrap_or(p))
            .collect();
        for v in files.viewer.iter_mut().chain(files.parked.iter_mut()) {
            if let Some(path) = remap(&v.path) {
                v.path = path;
                // El color depende de la extensión: con otro nombre hay que recalcularlo, y
                // las marcas y el diff eran de la ruta de antes.
                v.highlight = None;
                v.marks = gutter(root, Path::new(&v.path));
                if v.mode == ViewMode::Diff {
                    v.comments.clear();
                    v.draft = None;
                    v.diff =
                        forge_core::files::diff(root, Path::new(&v.path)).unwrap_or_else(|e| e);
                }
            }
            // Lo que esperaba a decidir sobre otro archivo también apunta a la ruta nueva.
            if let Some(Some(next)) = v.pending.as_mut()
                && let Some(path) = remap(next)
            {
                *next = path;
            }
        }
        if let Some(p) = files.confirm_trash.as_mut()
            && let Some(path) = remap(p)
        {
            *p = path;
        }
    }

    pub(super) fn trash_path(&mut self, i: usize, rel: &str) {
        let ws = &mut self.workspaces[i];
        ws.files.confirm_trash = None;
        ws.files.error = forge_core::files::trash(&ws.project.path, Path::new(rel)).err();
        if ws.files.error.is_none() {
            ws.files.drop_under(rel);
        }
    }
}

/// Un diff con las líneas añadidas en verde y las quitadas en rojo. Un clic en una línea
/// añadida o quitada abre su comentario; arriba se envían todos al agente.
fn diff_lines(
    ui: &mut egui::Ui,
    diff: &str,
    comments: &mut Vec<(usize, String, String)>,
    draft: &mut Option<(usize, String)>,
    cmds: &mut Vec<UiCmd>,
) {
    if diff.trim().is_empty() {
        ui.label(RichText::new(tr!("Sin cambios desde el último commit.")).color(theme::TEXT_3));
        return;
    }
    if !comments.is_empty() {
        let text = tr!("Enviar {n} comentarios al agente", n = comments.len());
        if theme::primary(ui, &text).clicked() {
            cmds.push(UiCmd::FilesSendComments);
        }
        ui.add_space(4.0);
    }
    ui.spacing_mut().item_spacing.y = 0.0;
    // Último encabezado de bloque (@@ …): sitúa la línea comentada para el agente.
    let mut hunk = "";
    for (n, line) in diff.lines().enumerate() {
        if line.starts_with("@@") {
            hunk = line;
        }
        let changed = (line.starts_with('+') && !line.starts_with("+++"))
            || (line.starts_with('-') && !line.starts_with("---"));
        let color = match line.chars().next() {
            Some('+') if changed => theme::GREEN,
            Some('-') if changed => theme::RED,
            Some('@') => theme::PURPLE,
            _ => theme::TEXT_3,
        };
        let label = ui.add(
            egui::Label::new(RichText::new(line).monospace().size(12.0).color(color)).sense(
                if changed {
                    egui::Sense::click()
                } else {
                    egui::Sense::hover()
                },
            ),
        );
        if changed
            && label
                .on_hover_text(tr!("Clic para comentar esta línea"))
                .clicked()
        {
            // Con un comentario a medias, otro clic no lo pisa.
            if draft.as_ref().is_none_or(|(_, t)| t.trim().is_empty()) {
                *draft = Some((n, String::new()));
            }
        }
        for (_, _, text) in comments.iter().filter(|(i, _, _)| *i == n) {
            ui.label(
                RichText::new(format!("   {} {text}", icon::CHAT_TEXT))
                    .size(12.0)
                    .color(theme::ACCENT),
            );
        }
        if draft.as_ref().is_some_and(|(i, _)| *i == n) {
            let mut done = None;
            if let Some((_, text)) = draft.as_mut() {
                ui.horizontal(|ui| {
                    let edit = ui.add(
                        egui::TextEdit::singleline(text)
                            .hint_text(tr!("Tu comentario…"))
                            .desired_width(280.0),
                    );
                    // Foco solo al abrir; después el campo lo conserva mientras se escribe.
                    if text.is_empty() {
                        edit.request_focus();
                    }
                    let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    if (theme::secondary(ui, tr!("Añadir")).clicked() || enter)
                        && !text.trim().is_empty()
                    {
                        done = Some(true);
                    }
                    if theme::secondary(ui, tr!("Cancelar")).clicked() {
                        done = Some(false);
                    }
                });
            }
            match done {
                Some(true) => {
                    if let Some((_, text)) = draft.take() {
                        let place = if hunk.is_empty() || line.starts_with("@@") {
                            line.to_string()
                        } else {
                            format!("{hunk} {line}")
                        };
                        comments.push((n, place, text));
                    }
                }
                Some(false) => *draft = None,
                None => {}
            }
        }
    }
}

/// El editor: texto con color de sintaxis, números de línea y la línea del cursor resaltada.
fn code_editor(
    ui: &mut egui::Ui,
    content: &mut String,
    path: &str,
    cache: &mut Option<(u64, Arc<egui::Galley>)>,
    marks: &[forge_core::files::GutterMark],
    peek: &mut Peek,
    find: &mut Option<Find>,
) {
    use std::hash::{Hash, Hasher};
    let hunks = forge_core::files::gutter_hunks(marks);
    // Si el texto cambió y el bloque ya no existe, el cuadro se cierra.
    if peek
        .first
        .is_some_and(|f| !hunks.iter().any(|h| h.first == f))
    {
        peek.first = None;
    }
    let mut peek_bottom: Option<f32> = None;
    let file_name = path.rsplit('/').next().unwrap_or(path).to_string();
    let font = FontId::monospace(13.0);
    let digits = (content.lines().count().max(1) + 1)
        .to_string()
        .len()
        .max(2);
    let gutter = digits as f32 * 8.0 + 22.0;
    let mut layouter = |ui: &egui::Ui, text: &dyn egui::TextBuffer, _wrap: f32| {
        let text = text.as_str();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut hasher);
        let key = hasher.finish();
        // Mientras el texto no cambie se reutiliza el mismo galley: nada se recalcula.
        if let Some((k, galley)) = cache.as_ref()
            && *k == key
        {
            return Arc::clone(galley);
        }
        let mut job = crate::highlight::layout(text, &file_name, font.clone(), theme::TEXT_2);
        job.wrap.max_width = f32::INFINITY; // el código no se parte: se desplaza de lado
        let galley = ui.ctx().fonts_mut(|f| f.layout_job(job));
        *cache = Some((key, Arc::clone(&galley)));
        galley
    };
    ui.horizontal_top(|ui| {
        let left = ui.cursor().min.x;
        ui.add_space(gutter);
        // Hueco para la línea del cursor: se rellena después, pero queda detrás del texto.
        let line_slot = ui.painter().add(egui::Shape::Noop);
        // Y para las coincidencias de ⌘F, encima de la línea del cursor y detrás del texto.
        let find_slot = ui.painter().add(egui::Shape::Noop);
        let out = egui::TextEdit::multiline(content)
            .id(editor_id(path))
            .font(FontId::monospace(13.0))
            .frame(egui::Frame::NONE)
            .desired_width(f32::INFINITY)
            .desired_rows(30)
            .layouter(&mut layouter)
            .show(ui);
        drag_autoscroll(ui, &out.response);
        let painter = ui.painter().clone();
        let origin = out.galley_pos;
        // La línea del cursor, resaltada detrás del texto.
        if let Some(range) = out.cursor_range {
            let at = out.galley.pos_from_cursor(range.primary);
            let line = Rect::from_min_max(
                egui::pos2(left + gutter - 6.0, origin.y + at.min.y),
                egui::pos2(out.response.rect.max.x, origin.y + at.max.y),
            );
            painter.set(
                line_slot,
                egui::Shape::rect_filled(line, 0.0, theme::SELECTED),
            );
        }
        let visible = ui.clip_rect().y_range();
        if let Some(find) = find.as_mut() {
            let rects = find_rects(&out.galley, origin, &find.matches, visible, find.current);
            if find.jump
                && let Some((_, rect)) = rects.iter().find(|(k, _)| *k == find.current)
            {
                ui.scroll_to_rect(rect.expand(24.0), Some(egui::Align::Center));
            }
            find.jump = false;
            let shapes = rects
                .into_iter()
                .filter(|(_, r)| r.max.y >= visible.min && r.min.y <= visible.max)
                .map(|(k, r)| {
                    let color = if k == find.current {
                        theme::ORANGE.gamma_multiply(0.55)
                    } else {
                        theme::YELLOW.gamma_multiply(0.22)
                    };
                    egui::Shape::rect_filled(r, 2.0, color)
                })
                .collect::<Vec<_>>();
            painter.set(find_slot, egui::Shape::Vec(shapes));
        }
        // Un número por línea de verdad (no por fila: el código no se parte).
        let mut n = 1;
        let mut new_line = true;
        for placed in &out.galley.rows {
            // Solo se pintan los números de las líneas a la vista.
            let y = origin.y + placed.pos.y;
            if new_line && y + 20.0 >= visible.min && y <= visible.max {
                painter.text(
                    egui::pos2(left + gutter - 12.0, y),
                    egui::Align2::RIGHT_TOP,
                    n,
                    FontId::monospace(12.0),
                    theme::TEXT_4,
                );
            }
            if new_line && y + 20.0 >= visible.min && y <= visible.max {
                let strip = Rect::from_min_size(
                    egui::pos2(left, y),
                    Vec2::new(gutter - 2.0, placed.height()),
                );
                gutter_mark(ui, marks, &hunks, peek, n, strip, left + gutter - 6.0);
            }
            if let Some(h) = peek.first.and_then(|f| hunks.iter().find(|h| h.first == f)) {
                if new_line && n == h.last {
                    peek_bottom = Some(y + placed.height());
                }
                if peek.goto && new_line && n == h.first {
                    ui.scroll_to_rect(
                        Rect::from_min_size(egui::pos2(left, y), Vec2::new(10.0, placed.height())),
                        Some(egui::Align::Center),
                    );
                    peek.goto = false;
                }
            }
            if new_line {
                n += 1;
            }
            new_line = placed.ends_with_newline;
        }
        // Si el bloque salió de la vista al hacer scroll, el cuadro no se pinta fuera del editor.
        if let Some(bottom) = peek_bottom.filter(|b| ui.clip_rect().y_range().contains(*b)) {
            peek_box(
                ui,
                content,
                &hunks,
                peek,
                egui::pos2(left + gutter - 6.0, bottom),
                ui.clip_rect().right(),
            );
        }
    });
}

/// Como VS Code: con una selección arrastrándose y el ratón por encima o por debajo de lo
/// visible del editor, el texto se desplaza solo (más rápido cuanto más lejos) aunque el ratón
/// no se mueva. El TextEdit pone el cursor bajo el ratón en cada fotograma, así que la
/// selección sigue al desplazamiento.
fn drag_autoscroll(ui: &egui::Ui, editor: &egui::Response) {
    if !editor.dragged() {
        return;
    }
    let Some(pointer) = ui.ctx().pointer_latest_pos() else {
        return;
    };
    let view = ui.clip_rect();
    // Cuánto se pasa el ratón del borde (con signo), en cada eje: el código no se parte, así
    // que también se desplaza de lado.
    let past = |at: f32, range: egui::Rangef| {
        if at > range.max {
            at - range.max
        } else if at < range.min {
            at - range.min
        } else {
            0.0
        }
    };
    let past = Vec2::new(
        past(pointer.x, view.x_range()),
        past(pointer.y, view.y_range()),
    );
    if past == Vec2::ZERO {
        return;
    }
    // Píxeles por segundo: de unas diez líneas a unas doscientas, según lo lejos que esté.
    let speed = |d: f32| {
        if d == 0.0 {
            0.0
        } else {
            (d.abs() * 12.0).clamp(200.0, 4000.0) * d.signum()
        }
    };
    let dt = ui.input(|i| i.stable_dt).min(0.1);
    ui.scroll_with_delta_animation(
        -Vec2::new(speed(past.x), speed(past.y)) * dt,
        egui::style::ScrollAnimation::none(),
    );
    // Sin eventos del ratón no llegan fotogramas: se piden mientras siga fuera.
    ui.ctx().request_repaint();
}

/// Si un agente cambió en disco el archivo abierto y no hay texto tuyo sin guardar, lo vuelve
/// a leer y recalcula las marcas. Con cambios sin guardar no se toca nada: guardar avisa.
fn follow_disk(root: &Path, v: &mut Viewer) {
    if v.content != v.saved || v.pending.is_some() {
        return;
    }
    let rel = Path::new(&v.path);
    let on_disk = std::fs::metadata(root.join(rel))
        .and_then(|m| m.modified())
        .ok();
    if on_disk == v.modified {
        return;
    }
    // Pase lo que pase se da por vista esta hora: un archivo borrado o ilegible no se relee.
    v.modified = on_disk;
    if let Ok(forge_core::files::Loaded::Text(text)) = forge_core::files::load(root, rel) {
        v.saved = text.clone();
        v.content = text;
        v.marks = gutter(root, rel);
        v.marks_live = (0, None);
        if v.mode == ViewMode::Diff {
            // El diff nuevo puede tener otras líneas: lo comentado ya no vale.
            v.comments.clear();
            v.draft = None;
            v.diff = forge_core::files::diff(root, rel).unwrap_or_else(|e| e);
        }
    }
}

/// Autoguardado: guarda tras una pausa sin escribir (como VS Code). No escribe en cada tecla ni
/// repite un guardado que falló (por ejemplo, el archivo cambió por fuera) hasta que el texto cambie.
fn autosave_tick(v: &mut Viewer, ctx: &egui::Context, cmds: &mut Vec<UiCmd>) {
    use std::hash::{Hash, Hasher};
    const PAUSE: std::time::Duration = std::time::Duration::from_millis(1000);
    if v.content == v.saved {
        v.auto = (0, None, 0);
        return;
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    v.content.hash(&mut hasher);
    let key = hasher.finish().max(1);
    if key == v.auto.2 {
        return;
    }
    if v.auto.0 != key {
        v.auto.0 = key;
        v.auto.1 = Some(std::time::Instant::now());
    }
    let waited = v.auto.1.map_or(PAUSE, |at| at.elapsed());
    if waited >= PAUSE {
        v.auto.2 = key;
        cmds.push(UiCmd::FilesSave);
    } else {
        ctx.request_repaint_after(PAUSE - waited);
    }
}

/// Mantiene las marcas del margen al día mientras se escribe: tras una pausa breve compara el
/// texto con el último commit; sin cambios sin guardar vuelven las del disco.
fn live_marks(v: &mut Viewer, root: &Path, ctx: &egui::Context) {
    use std::hash::{Hash, Hasher};
    const PAUSE: std::time::Duration = std::time::Duration::from_millis(250);
    if v.content == v.saved {
        if v.marks_live.0 != 0 {
            v.marks = gutter(root, Path::new(&v.path));
            v.marks_live = (0, None);
        }
        return;
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    v.content.hash(&mut hasher);
    let key = hasher.finish().max(1);
    if key == v.marks_live.0 {
        return;
    }
    match v.marks_live.1 {
        Some(at) if at.elapsed() < PAUSE => ctx.request_repaint_after(PAUSE),
        _ => {
            v.marks = forge_core::files::live_gutter_marks(root, Path::new(&v.path), &v.content);
            v.marks_live = (key, Some(std::time::Instant::now()));
        }
    }
}

/// Marcas del margen de un archivo; sin Git o sin cambios, ninguna.
fn gutter(root: &Path, rel: &Path) -> Vec<forge_core::files::GutterMark> {
    forge_core::files::diff(root, rel)
        .map(|d| forge_core::files::gutter_marks(&d))
        .unwrap_or_default()
}

/// Barra de color junto a la línea `n` si cambió: verde añadida, azul cambiada, triángulo rojo
/// si se quitó algo justo debajo. Toda la franja `strip` (números y barra) se puede pulsar para
/// abrir o cerrar el detalle del bloque de cambio.
fn gutter_mark(
    ui: &mut egui::Ui,
    marks: &[forge_core::files::GutterMark],
    hunks: &[forge_core::files::Hunk],
    peek: &mut Peek,
    n: usize,
    strip: Rect,
    x: f32,
) {
    use forge_core::files::MarkKind;
    let (y, height) = (strip.min.y, strip.height());
    let mut marked = false;
    for m in marks.iter().filter(|m| m.line == n) {
        marked = true;
        let (color, bar) = match m.kind {
            MarkKind::Added => (
                theme::GREEN,
                Rect::from_min_size(egui::pos2(x, y), Vec2::new(4.0, height)),
            ),
            MarkKind::Modified => (
                theme::ACCENT,
                Rect::from_min_size(egui::pos2(x, y), Vec2::new(4.0, height)),
            ),
            MarkKind::Deleted => (
                theme::RED,
                Rect::from_min_size(egui::pos2(x, y + height - 1.5), Vec2::new(10.0, 3.0)),
            ),
        };
        ui.painter().rect_filled(bar, 0.0, color);
    }
    if !marked {
        return;
    }
    let hit = ui
        .interact(strip, ui.id().with(("gutter", n)), egui::Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    hit.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, true, tr!("Ver el cambio"))
    });
    if hit.clicked()
        && let Some(h) = hunks
            .iter()
            .find(|h| n >= h.first && n <= h.last.max(h.first))
    {
        peek.first = if peek.first == Some(h.first) {
            None
        } else {
            Some(h.first)
        };
    }
}

/// El detalle de un cambio bajo su última línea, encima del código: lo quitado en rojo, lo
/// añadido en verde y flechas para ir al cambio anterior o al siguiente.
fn peek_box(
    ui: &mut egui::Ui,
    content: &str,
    hunks: &[forge_core::files::Hunk],
    peek: &mut Peek,
    pos: egui::Pos2,
    right: f32,
) {
    let Some(at) = peek
        .first
        .and_then(|f| hunks.iter().position(|h| h.first == f))
    else {
        return;
    };
    let h = &hunks[at];
    // Esc cierra el cuadro y no llega a nadie más.
    if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape)) {
        peek.first = None;
        peek.goto = false;
        return;
    }
    let width = (right - pos.x - 12.0).max(260.0);
    egui::Area::new(ui.id().with("gutter-peek"))
        .order(egui::Order::Foreground)
        .fixed_pos(pos)
        .show(ui.ctx(), |ui| {
            egui::Frame::NONE
                .fill(theme::SURFACE)
                .stroke(egui::Stroke::new(1.0, theme::SEPARATOR))
                .corner_radius(6.0)
                .inner_margin(egui::Margin::same(6))
                .show(ui, |ui| {
                    ui.set_width(width);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(tr!(
                                "Cambio {p0} de {p1}",
                                p0 = at + 1,
                                p1 = hunks.len()
                            ))
                            .size(11.5)
                            .color(theme::TEXT_3),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if theme::icon_button(ui, icon::X, tr!("Cerrar")).clicked() {
                                peek.first = None;
                            }
                            if theme::icon_button(ui, icon::ARROW_DOWN, tr!("Cambio siguiente"))
                                .clicked()
                            {
                                peek.first = Some(hunks[(at + 1) % hunks.len()].first);
                                peek.goto = true;
                            }
                            if theme::icon_button(ui, icon::ARROW_UP, tr!("Cambio anterior"))
                                .clicked()
                            {
                                peek.first =
                                    Some(hunks[(at + hunks.len() - 1) % hunks.len()].first);
                                peek.goto = true;
                            }
                        });
                    });
                    let line = |ui: &mut egui::Ui, sign: &str, text: &str, color: Color32| {
                        egui::Frame::NONE
                            .fill(color.gamma_multiply(0.18))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(
                                    RichText::new(format!("{sign} {text}"))
                                        .monospace()
                                        .size(12.5)
                                        .color(color),
                                );
                            });
                    };
                    for l in &h.removed {
                        line(ui, "-", l, theme::RED);
                    }
                    if !h.deleted_only {
                        for l in content.lines().skip(h.first - 1).take(h.last + 1 - h.first) {
                            line(ui, "+", l, theme::GREEN);
                        }
                    }
                });
        });
}

/// Icono y color de un archivo según su extensión.
fn file_glyph(name: &str) -> (&'static str, Color32) {
    let ext = name.rsplit_once('.').map_or("", |(_, e)| e).to_lowercase();
    match ext.as_str() {
        "rs" => (icon::FILE_RS, theme::ORANGE),
        "ts" => (icon::FILE_TS, theme::ACCENT),
        "tsx" => (icon::FILE_TSX, theme::ACCENT),
        "js" | "mjs" | "cjs" => (icon::FILE_JS, theme::YELLOW),
        "jsx" => (icon::FILE_JSX, theme::YELLOW),
        "py" => (icon::FILE_PY, theme::ACCENT),
        "c" | "h" => (icon::FILE_C, theme::ACCENT),
        "cpp" | "cc" | "hpp" => (icon::FILE_CPP, theme::ACCENT),
        "css" | "scss" => (icon::FILE_CSS, theme::PURPLE),
        "html" | "htm" => (icon::FILE_HTML, theme::ORANGE),
        "vue" => (icon::FILE_VUE, theme::GREEN),
        "md" | "markdown" => (icon::FILE_MD, theme::TEXT_2),
        "json" | "toml" | "yaml" | "yml" | "ini" | "lock" => (icon::FILE_CODE, theme::TEXT_3),
        "sql" => (icon::FILE_SQL, theme::TEXT_3),
        "csv" => (icon::FILE_CSV, theme::GREEN),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "ico" => (icon::FILE_IMAGE, theme::PURPLE),
        "svg" => (icon::FILE_SVG, theme::PURPLE),
        "pdf" => (icon::FILE_PDF, theme::RED),
        "zip" | "gz" | "tar" | "dmg" => (icon::FILE_ARCHIVE, theme::TEXT_3),
        "mp3" | "wav" => (icon::FILE_AUDIO, theme::TEXT_3),
        "mp4" | "mov" => (icon::FILE_VIDEO, theme::TEXT_3),
        "txt" => (icon::FILE_TXT, theme::TEXT_3),
        _ => (icon::FILE, theme::TEXT_3),
    }
}

/// Los archivos que coinciden con lo escrito en el buscador (difuso, mejores primero).
fn search_files<'a>(all: &'a [String], query: &str) -> Vec<&'a String> {
    let mut found: Vec<(i32, &String)> = all
        .iter()
        .filter_map(|p| super::palette::fuzzy(query, p).map(|s| (s, p)))
        .collect();
    found.sort_by_key(|(s, p)| (-s, p.len()));
    found.into_iter().take(100).map(|(_, p)| p).collect()
}

/// Coincidencias de `query` en `content` sin distinguir mayúsculas, como rangos en caracteres
/// (no en bytes: el editor de egui cuenta caracteres). Se compara carácter a carácter: pasar
/// todo a minúsculas antes movería los rangos (hay letras que cambian de longitud).
pub fn find_matches(content: &str, query: &str) -> Vec<(usize, usize)> {
    let query: Vec<char> = query.chars().collect();
    if query.is_empty() {
        return Vec::new();
    }
    let text: Vec<char> = content.chars().collect();
    let same = |a: char, b: char| a == b || a.to_lowercase().eq(b.to_lowercase());
    let mut found = Vec::new();
    let mut at = 0;
    while at + query.len() <= text.len() {
        if text[at..at + query.len()]
            .iter()
            .zip(&query)
            .all(|(a, b)| same(*a, *b))
        {
            found.push((at, at + query.len()));
            at += query.len();
        } else {
            at += 1;
        }
    }
    found
}

/// Id del editor de cada archivo: con él se sabe si ⌘F se pulsó con el foco en el editor, y
/// cada pestaña guarda su propio historial de deshacer (con uno compartido, ⌘Z en una pestaña
/// traería el texto de otra).
pub(super) fn editor_id(path: &str) -> egui::Id {
    egui::Id::new(("forge-code-editor", path))
}

/// Id del cuadro de la búsqueda en el archivo.
pub(super) fn find_box_id() -> egui::Id {
    egui::Id::new("forge-editor-find")
}

/// El rectángulo (con su número) de las coincidencias en las filas `visible` y de la `current`
/// esté donde esté, para poder saltar a ella. Recorre las filas una sola vez: el código no se
/// parte, así que una coincidencia cabe en su fila. Las coincidencias son del texto de antes
/// de la tecla de este fotograma: las que la edición dejó atrás se saltan.
pub(super) fn find_rects(
    galley: &egui::Galley,
    origin: egui::Pos2,
    matches: &[(usize, usize)],
    visible: egui::Rangef,
    current: usize,
) -> Vec<(usize, Rect)> {
    let mut rects = Vec::new();
    let mut next = 0;
    let mut row_start = 0;
    for placed in &galley.rows {
        let len = placed.row.char_count_excluding_newline().0;
        let row_end = row_start + len;
        let y = origin.y + placed.pos.y;
        let shown = y + placed.height() >= visible.min && y <= visible.max;
        while let Some(&(start, end)) = matches.get(next) {
            if start > row_end || (start == row_end && placed.ends_with_newline) {
                break;
            }
            next += 1;
            if start < row_start || !(shown || next - 1 == current) {
                continue;
            }
            let x = |c: usize| placed.row.x_offset(egui::text::CharIndex(c - row_start));
            let min = origin + placed.pos.to_vec2() + Vec2::new(x(start), 0.0);
            let width = (x(end.min(row_end)) - x(start)).max(2.0);
            rects.push((
                next - 1,
                Rect::from_min_size(min, Vec2::new(width, placed.height())),
            ));
        }
        row_start += placed.char_count_including_newline().0;
    }
    rects
}

/// La barra de ⌘F encima del editor: cuadro, contador, anterior/siguiente y cerrar. Intro y
/// ⇧Intro y Esc solo se las queda mientras se escribe en el cuadro: en el editor siguen siendo
/// del editor (y Esc, del cuadro de cambios).
fn find_bar(ui: &mut egui::Ui, v: &mut Viewer) {
    use std::hash::{Hash, Hasher};
    let ctx = ui.ctx().clone();
    let typing = ctx.memory(|m| m.has_focus(find_box_id()));
    // ⇧Intro antes que Intro: `consume_key` sin ⇧ también se come ⇧Intro.
    let (escape, back, enter) = ctx.input_mut(|i| {
        (
            typing && i.consume_key(egui::Modifiers::NONE, Key::Escape),
            typing && i.consume_key(egui::Modifiers::SHIFT, Key::Enter),
            typing && i.consume_key(egui::Modifiers::NONE, Key::Enter),
        )
    });
    let Viewer {
        content,
        find,
        path,
        ..
    } = v;
    let Some(f) = find.as_mut() else {
        return;
    };
    if escape {
        *find = None;
        ctx.memory_mut(|m| m.request_focus(editor_id(path)));
        return;
    }
    let mut step: isize = if enter {
        1
    } else if back {
        -1
    } else {
        0
    };
    let mut close = false;
    ui.horizontal(|ui| {
        let edit = ui.add(
            egui::TextEdit::singleline(&mut f.query)
                .id(find_box_id())
                // Con Esc egui suelta el foco antes de dibujar: así sigue aquí y cierra la barra.
                .event_filter(egui::EventFilter {
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: true,
                    tab: false,
                })
                .hint_text(tr!("Buscar en el archivo"))
                .desired_width((ui.available_width() - 150.0).max(80.0)),
        );
        if std::mem::take(&mut f.focus) || enter || back {
            edit.request_focus();
        }
        // Se busca de nuevo solo si cambió el texto o lo buscado.
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (content.as_str(), f.query.as_str()).hash(&mut hasher);
        let key = hasher.finish();
        if key != f.key {
            f.key = key;
            f.matches = find_matches(content, &f.query);
            if edit.changed() {
                f.current = 0;
                f.jump = true;
            }
            f.current = f.current.min(f.matches.len().saturating_sub(1));
        }
        let count = if f.matches.is_empty() {
            tr!("0 de 0").to_string()
        } else {
            tr!("{n} de {total}", n = f.current + 1, total = f.matches.len())
        };
        ui.label(RichText::new(count).size(11.0).color(theme::TEXT_3));
        let small = |ui: &mut egui::Ui, glyph: &str, tip: &str| {
            theme::icon_button_sized(ui, glyph, tip, 20.0, theme::TEXT_2).clicked()
        };
        if small(ui, icon::CARET_UP, tr!("Anterior (⇧↩)")) {
            step = -1;
        }
        if small(ui, icon::CARET_DOWN, tr!("Siguiente (↩)")) {
            step = 1;
        }
        if small(ui, icon::X, tr!("Cerrar (Esc)")) {
            close = true;
        }
    });
    if close {
        *find = None;
        return;
    }
    if step != 0 && !f.matches.is_empty() {
        let len = f.matches.len() as isize;
        f.current = (f.current as isize + step).rem_euclid(len) as usize;
        f.jump = true;
    }
}

/// Guarda el archivo, salvo que haya cambiado en disco desde que se leyó (un agente): así no
/// se pisa lo suyo.
fn save_viewer(root: &Path, v: &mut Viewer) -> Result<(), String> {
    let rel = Path::new(&v.path);
    let on_disk = std::fs::metadata(root.join(rel))
        .and_then(|m| m.modified())
        .ok();
    if on_disk != v.modified {
        return Err(tr!(
            "El archivo cambió fuera del editor (¿un agente?). Ciérralo y ábrelo otra vez para no pisar esos cambios."
        )
        .to_string());
    }
    forge_core::files::save(root, rel, &v.content)?;
    v.saved = v.content.clone();
    v.modified = std::fs::metadata(root.join(rel))
        .and_then(|m| m.modified())
        .ok();
    v.marks = gutter(root, rel);
    if v.mode == ViewMode::Diff {
        v.diff = forge_core::files::diff(root, rel).unwrap_or_else(|e| e);
    }
    Ok(())
}

/// La fila de pestañas sobre el archivo abierto (solo con dos o más). Cada pestaña es un
/// clic para ir a ella, con su punto si tiene cambios y su ✕ para cerrarla.
fn tab_row(ui: &mut egui::Ui, files: &FilesView, cmds: &mut Vec<UiCmd>) {
    let row = files.tab_paths();
    if row.len() < 2 {
        return;
    }
    let active = files.viewer.as_ref().map(|v| v.path.as_str());
    egui::ScrollArea::horizontal()
        .id_salt("file-tabs")
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                for (path, unsaved) in row {
                    let selected = active == Some(path);
                    let name = path.rsplit('/').next().unwrap_or(path);
                    // Los nombres muy largos se recortan (el completo, al pasar por encima).
                    let shown = if name.chars().count() > 28 {
                        format!("{}…", name.chars().take(26).collect::<String>())
                    } else {
                        name.to_string()
                    };
                    let font = FontId::proportional(12.5);
                    let color = if selected { theme::TEXT } else { theme::TEXT_3 };
                    let galley = ui.painter().layout_no_wrap(shown, font, color);
                    let dot = if unsaved { 12.0 } else { 0.0 };
                    let size = Vec2::new(galley.size().x + dot + 40.0, 26.0);
                    // La pestaña se registra antes que su ✕: el ✕ queda encima y recibe su clic.
                    let (rect, tab) = ui.allocate_exact_size(size, Sense::click());
                    // Cuando cambia la activa, la fila se desplaza hasta ella.
                    let seen = egui::Id::new("file-tabs-active");
                    if selected && ui.data(|d| d.get_temp::<String>(seen)).as_deref() != Some(path)
                    {
                        ui.scroll_to_rect(rect, None);
                        ui.data_mut(|d| d.insert_temp(seen, path.to_string()));
                    }
                    tab.widget_info(|| {
                        egui::WidgetInfo::selected(
                            egui::WidgetType::SelectableLabel,
                            true,
                            selected,
                            tr!("Pestaña {name}", name = name),
                        )
                    });
                    let fill = if selected {
                        theme::SURFACE
                    } else if tab.hovered() {
                        theme::SURFACE_HOVER.gamma_multiply(0.5)
                    } else {
                        egui::Color32::TRANSPARENT
                    };
                    ui.painter().rect_filled(rect, 6.0, fill);
                    let text_at =
                        egui::pos2(rect.min.x + 10.0, rect.center().y - galley.size().y / 2.0);
                    ui.painter().galley(text_at, galley, color);
                    if unsaved {
                        ui.painter().circle_filled(
                            egui::pos2(rect.max.x - 34.0, rect.center().y),
                            3.0,
                            theme::YELLOW,
                        );
                    }
                    let close = Rect::from_center_size(
                        egui::pos2(rect.max.x - 15.0, rect.center().y),
                        Vec2::splat(18.0),
                    );
                    let closed = ui
                        .put(close, |ui: &mut egui::Ui| {
                            theme::icon_button_sized(
                                ui,
                                icon::X,
                                &tr!("Cerrar {name}", name = name),
                                16.0,
                                theme::TEXT_3,
                            )
                        })
                        .clicked();
                    if closed {
                        cmds.push(UiCmd::FilesCloseTab(path.to_string()));
                    } else if tab.on_hover_text(path).clicked() && !selected {
                        cmds.push(UiCmd::FilesOpen(path.to_string()));
                    }
                }
            });
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_takes_the_color_of_its_most_important_change() {
        let changes: HashMap<String, char> = [
            ("src/a.rs", '?'),
            ("src/deep/b.rs", 'M'),
            ("docs/c.md", 'A'),
            ("srcx/d.rs", 'D'),
        ]
        .into_iter()
        .map(|(p, c)| (p.to_string(), c))
        .collect();
        // Lo modificado pesa más que lo nuevo, también varios niveles abajo.
        assert_eq!(folder_code(&changes, "src"), Some('M'));
        assert_eq!(folder_code(&changes, "src/deep"), Some('M'));
        assert_eq!(folder_code(&changes, "docs"), Some('A'));
        // «src» no incluye «srcx»; sin cambios dentro, nada.
        assert_eq!(folder_code(&changes, "srcx"), Some('D'));
        assert_eq!(folder_code(&changes, "other"), None);
    }

    #[test]
    fn the_search_finds_files_by_a_part_of_their_path_best_first() {
        let all: Vec<String> = [
            "src/app/mod.rs",
            "src/main.rs",
            "README.md",
            "docs/model.md",
        ]
        .map(String::from)
        .to_vec();
        let found = search_files(&all, "main");
        assert_eq!(found.first().map(|s| s.as_str()), Some("src/main.rs"));
        assert!(!found.iter().any(|p| p.as_str() == "README.md"));
        assert!(search_files(&all, "zzzz").is_empty());
    }

    #[test]
    fn the_editor_split_leaves_room_for_both_parts() {
        let rest = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(800.0, 600.0));
        // Sin valor guardado, el archivo ocupa algo más de la mitad.
        assert_eq!(App::editor_y(rest, 0.0), 372.0);
        // Arrastrar hasta los extremos nunca deja menos de 120 px a nadie.
        assert_eq!(App::editor_y(rest, 0.01), 120.0);
        assert_eq!(App::editor_y(rest, 0.99), 480.0);
        // Un hueco diminuto no rompe nada.
        let tiny = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(800.0, 100.0));
        assert!(App::editor_y(tiny, 0.5).is_finite());
    }

    #[test]
    fn each_kind_of_file_gets_its_own_icon() {
        assert_eq!(file_glyph("lib.rs").0, icon::FILE_RS);
        assert_eq!(file_glyph("App.TSX").0, icon::FILE_TSX);
        assert_eq!(file_glyph("notes").0, icon::FILE);
    }
}
