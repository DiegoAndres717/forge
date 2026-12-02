// Ventana principal: inicio con proyectos recientes, barra lateral y workspaces abiertos.
use forge_core::tr;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, FontId, Key, Modifiers, Rect, RichText, Sense, Vec2};

use crate::layout::{Dir, PanelId, Toward};
use crate::processes;
use crate::theme::{self, icon};
use crate::workspace::{AllowForm, NoteForm, Workspace, WsAction, tilde, tone_color};
use crate::{Settings, load_settings, metrics};
use forge_core::accounts::Account;
use forge_core::agents;
use forge_core::candidate;
use forge_core::guard::{self, Rules, Stage};
use forge_core::hooks;
use forge_core::project::{self, Project, SavedCommand};
use forge_core::store::{self, Store};

const SIDEBAR: f32 = 240.0;
/// Ancho del cajón derecho (Guard, Memoria, Planes, Git y Archivos) al empezar; se arrastra.
const GUARD_WIDTH: f32 = 440.0;
/// Lo más estrecho que se puede dejar el cajón, y lo mínimo que conserva el workspace.
const DRAWER_MIN: f32 = 240.0;
const WORKSPACE_MIN: f32 = 320.0;

mod agent_rows;
mod approvals;
mod chrome;
mod editors;
mod files_panel;
mod files_watch;
mod git_panel;
mod guard_form;
mod guard_panel;
mod ideas_panel;
mod keep_awake;
mod memory_panel;
mod menu;
mod new_agent;
mod notify;
mod palette;
mod parallel_launch;
mod project_forms;
mod semantic;
mod settings;
mod sidebar;
mod update;
mod welcome;
mod worktrees_panel;

pub use files_panel::FilesView;
use guard_panel::*;
use ideas_panel::IdeasTarget;

/// "2.1.293 (Claude Code)" → "2.1.293"; "codex-cli 0.159.2" → "0.159.2".
fn short_version(v: &str) -> String {
    v.split_whitespace()
        .find(|w| w.chars().next().is_some_and(|c| c.is_ascii_digit()))
        .unwrap_or(v)
        .to_string()
}

/// 1468006400 → "1,4 GB"
pub(crate) fn human_bytes(bytes: u64) -> String {
    let gb = bytes as f64 / 1_073_741_824.0;
    if gb >= 1.0 {
        let text = format!("{gb:.1} GB");
        match forge_core::i18n::lang() {
            forge_core::i18n::Lang::Es => text.replace('.', ","),
            forge_core::i18n::Lang::En => text,
        }
    } else {
        format!("{} MB", bytes / 1_048_576)
    }
}

const SAVE_EVERY: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    Ws(WsAction),
    FontBigger,
    FontSmaller,
    FontReset,
    Home,
    Switch(usize),
    OpenFolder,
    CloseProject,
    /// Abre el proyecto activo en el editor preferido (⌘⇧E).
    OpenInEditor,
    ToggleSidebar,
    ToggleGuard,
    OpenDefaultAgent,
    ToggleMemory,
    ToggleIdeas,
    ToggleGit,
    /// ⌘J: oculta o muestra las terminales mientras hay un archivo abierto (como VS Code).
    ToggleTerminal,
    Palette,
    Settings,
    /// ⌃⌥Tab: proyecto usado antes (repetido rápido, sigue retrocediendo).
    NextRecent,
}

/// Atajos globales: con ⌘ en macOS y con Ctrl+Shift/Ctrl+Alt en Linux y Windows, nunca
/// con Ctrl a secas, para no robar teclas al shell (ver `command_mods`).
pub fn shortcut(key: Key, m: Modifiers) -> Option<Action> {
    shortcut_for(key, m, cfg!(target_os = "macos"))
}

/// Modificadores de un atajo de Forge como (⇧, ⌥) de macOS. Fuera de macOS, ⌘ es
/// Ctrl+Shift, ⌘⇧ es Ctrl+Alt y ⌘⌥ es Ctrl+Alt+Shift: Ctrl a secas es del shell.
pub(crate) fn command_mods(m: Modifiers, mac: bool) -> Option<(bool, bool)> {
    if mac {
        return (m.mac_cmd && !m.ctrl).then_some((m.shift, m.alt));
    }
    match (m.ctrl, m.shift, m.alt) {
        (true, true, false) => Some((false, false)),
        (true, false, true) => Some((true, false)),
        (true, true, true) => Some((false, true)),
        _ => None,
    }
}

fn shortcut_for(key: Key, m: Modifiers, mac: bool) -> Option<Action> {
    let (shift, alt) = command_mods(m, mac)?;
    let digits = [
        Key::Num1,
        Key::Num2,
        Key::Num3,
        Key::Num4,
        Key::Num5,
        Key::Num6,
        Key::Num7,
        Key::Num8,
        Key::Num9,
    ];
    if let Some(n) = digits
        .iter()
        .position(|k| *k == key)
        .filter(|_| !shift && !alt)
    {
        return Some(Action::Switch(n));
    }
    Some(match (key, shift, alt) {
        (Key::D, true, false) => Action::Ws(WsAction::Split(Dir::Column)),
        (Key::D, false, false) => Action::Ws(WsAction::Split(Dir::Row)),
        (Key::T, false, false) => Action::Ws(WsAction::NewTerminal),
        (Key::W, true, false) => Action::CloseProject,
        (Key::E, true, false) => Action::OpenInEditor,
        (Key::W, false, false) => Action::Ws(WsAction::Close),
        (Key::Enter, false, false) => Action::Ws(WsAction::ToggleMaximize),
        // ⌘⌥flechas (como iTerm): ⌥flechas sola mueve por palabras en el shell.
        (Key::ArrowLeft, false, true) => Action::Ws(WsAction::Focus(Toward::Left)),
        (Key::ArrowRight, false, true) => Action::Ws(WsAction::Focus(Toward::Right)),
        (Key::ArrowUp, false, true) => Action::Ws(WsAction::Focus(Toward::Up)),
        (Key::ArrowDown, false, true) => Action::Ws(WsAction::Focus(Toward::Down)),
        (Key::OpenBracket, false, false) => Action::Ws(WsAction::Cycle(-1)),
        (Key::CloseBracket, false, false) => Action::Ws(WsAction::Cycle(1)),
        // ⌘⇧[ / ⌘⇧]: terminal anterior/siguiente del panel (como VS Code).
        (Key::OpenBracket | Key::OpenCurlyBracket, true, false) => {
            Action::Ws(WsAction::CycleTab(-1))
        }
        (Key::CloseBracket | Key::CloseCurlyBracket, true, false) => {
            Action::Ws(WsAction::CycleTab(1))
        }
        (Key::Plus | Key::Equals, _, false) => Action::FontBigger,
        (Key::Minus, false, false) => Action::FontSmaller,
        (Key::Num0, false, false) => Action::FontReset,
        (Key::O, false, false) => Action::OpenFolder,
        (Key::H, true, false) => Action::Home,
        (Key::B, false, false) => Action::ToggleSidebar,
        (Key::G, false, false) => Action::ToggleGuard,
        (Key::G, true, false) => Action::ToggleGit,
        (Key::F, false, false) => Action::Ws(WsAction::Find),
        (Key::A, true, false) => Action::OpenDefaultAgent,
        (Key::M, true, false) => Action::ToggleMemory,
        (Key::I, true, false) => Action::ToggleIdeas,
        (Key::J, false, false) => Action::ToggleTerminal,
        (Key::K | Key::P, false, false) => Action::Palette,
        (Key::Comma, false, false) => Action::Settings,
        _ => return None,
    })
}

/// Acciones pedidas desde la UI (inicio y barra lateral); se aplican al final del frame.
enum UiCmd {
    Home,
    /// El «+» de la barra lateral: el diálogo «Nuevo agente».
    NewAgentOpen,
    /// Crear lo pedido en el diálogo «Nuevo agente».
    NewAgentCreate,
    /// Pastilla de actualización: descargar o reiniciar con la versión nueva.
    Update,
    /// Buscar actualizaciones ahora (⌘K, Ajustes).
    CheckUpdates,
    Activate(usize),
    Close(usize),
    /// Mueve el proyecto `from` a la ranura `to` (0..=n, antes del que está ahí).
    MoveProject(usize, usize),
    /// Abre en el editor un archivo de `.forge/` del proyecto activo.
    EditFile(&'static str),
    /// Abre la ventana de Ajustes.
    OpenSettings,
    CloseSettings,
    /// Abre Ajustes en una pestaña.
    OpenSettingsTab(settings::SettingsTab),
    /// Abre la paleta de comandos (⌘K).
    OpenPalette,
    /// Vuelve a mostrar la bienvenida.
    ShowWelcome,
    /// Cambia el idioma de la interfaz (se guarda para la próxima vez).
    SetLang(forge_core::i18n::Lang),
    /// Duerme el proyecto: cierra sus terminales y procesos y conserva el layout.
    Sleep(usize),
    OpenFolder,
    /// Abre un proyecto en un editor (bundle id; `None` = el preferido).
    OpenInEditor(usize, Option<&'static str>),
    Open(PathBuf),
    Forget(PathBuf),
    RunCommand(SavedCommand),
    CreateConfig,
    ResetLayout,
    ReloadConfig,
    EditConfig,
    Start(String),
    Stop(String),
    Restart(String),
    ShowProcess(String),
    StartAll,
    StopAll,
    ToggleGuard,
    ToggleMemory,
    ToggleGit,
    ToggleFiles,
    FilesToggleDir(String),
    FilesTrashAsk(String),
    /// Ruta a la papelera y si se recuerda no volver a preguntar.
    FilesTrash(String, bool),
    FilesOpen(String),
    FilesCloseViewer,
    /// Cierra la pestaña de esa ruta (si tiene cambios sin guardar, la enseña y pregunta).
    FilesCloseTab(String),
    FilesDiscard,
    FilesKeepEditing,
    FilesMode(files_panel::ViewMode),
    FilesSave,
    /// Oculta o muestra las terminales bajo el archivo abierto.
    ToggleTerminal,
    /// Muestra un archivo del árbol en el Finder.
    FilesReveal(String),
    /// Abrir una terminal en esa carpeta del proyecto (o en la del archivo): ruta relativa.
    FilesOpenTerminal(String),
    /// Empieza a nombrar un archivo (`false`) o carpeta (`true`) nuevo dentro de la carpeta.
    FilesNewItem(String, bool),
    /// Crea lo que se está nombrando: carpeta, si es carpeta y nombre.
    FilesCreate(String, bool, String),
    /// Deja de nombrar lo nuevo.
    FilesCancelNew,
    /// Empieza a escribir el nombre nuevo de un archivo o carpeta del árbol.
    FilesRenameStart(String),
    /// Renombra la ruta con el nombre escrito.
    FilesRename(String, String),
    /// Deja de renombrar.
    FilesCancelRename,
    /// Manda al agente los comentarios hechos sobre el diff del archivo abierto.
    FilesSendComments,
    GitStage(Vec<String>),
    GitUnstage(Vec<String>),
    GitDiscardAsk(forge_core::git::FileChange),
    GitDiscard(forge_core::git::FileChange),
    GitSwitch(String),
    GitNewBranch(String),
    GitNewBranchCancel,
    /// Diff de un archivo en un panel: (ruta, preparado).
    GitDiff(String, bool),
    /// `git pull` / `git push` en un panel.
    GitRun(&'static str),
    GitCommit,
    ToggleIdeas,
    /// Abre Ideas con el foco en "Nueva idea…" (la general si no hay proyecto activo).
    NewIdea,
    IdeaAdd(IdeasTarget),
    IdeaSet(IdeasTarget, i64, &'static str),
    /// Abre (Some) o cierra (None) la edición de una idea.
    IdeaEdit(IdeasTarget, Option<i64>),
    IdeaSave(IdeasTarget),
    IdeaDelete(IdeasTarget, i64),
    /// Estado de una fase de un plan (índice desde 0).
    PhaseSet(IdeasTarget, i64, usize, &'static str),
    /// Tachar o destachar una tarea: (plan, fase, tarea, hecha).
    TaskToggle(IdeasTarget, i64, usize, usize, bool),
    /// Añadir la fase escrita en "Añadir fase".
    PhaseAdd(IdeasTarget, i64),
    /// Pedir al agente por defecto que planifique por fases una idea del backlog.
    PlanWithAgent(i64),
    /// «Continuar con esta fase»: escribir en la terminal activa qué fase seguir y pulsar
    /// Enter (plan, fase desde 0).
    ContinuePhase(i64, usize),
    /// Revisar una fase con el agente elegido: (plan, fase, id del agente).
    ReviewPhase(i64, usize, String),
    /// Cambiar el revisor que se ofrece al terminar una fase: (plan, id de la fase, agente).
    ReviewOfferPick(i64, String, String),
    /// Descartar la oferta de revisión de una fase (se recuerda): (plan, id de la fase).
    ReviewOfferDismiss(i64, String),
    /// Mandar los comentarios abiertos de una fase al agente elegido para que los corrija:
    /// (plan, fase, id del agente).
    FixPhase(i64, usize, String),
    /// Lanzar fases de un plan en paralelo, una terminal y un worktree por fase:
    /// (plan, fases desde 0, id del agente).
    LaunchParallel(i64, Vec<usize>, String),
    /// Proponer qué recordar de los comentarios resueltos de una fase: (plan, fase).
    LearnOpen(IdeasTarget, i64, usize),
    /// Guardar lo marcado en la memoria (y dar por vistas las demás propuestas).
    /// (plan, id de la fase)
    LearnSave(IdeasTarget, i64, String),
    /// No recordar nada de estas propuestas (y no volver a proponerlas): (plan, id de la fase).
    LearnDiscard(IdeasTarget, i64, String),
    /// Cerrar la lista sin guardar ni descartar: (plan, id de la fase).
    LearnClose(IdeasTarget, i64, String),
    /// Resolver (true) o reabrir (false) un comentario de revisión.
    CommentSet(IdeasTarget, i64, bool),
    /// Borrar un comentario de revisión.
    CommentDelete(IdeasTarget, i64),
    /// Lo que el dueño decide de un hallazgo: fallo real, estilo, descartado o pendiente.
    CommentOutcome(IdeasTarget, i64, forge_core::review_stats::Outcome),
    MemorySave,
    /// Abre la memoria con el formulario de nota nueva.
    NewNote,
    MemoryDelete(i64),
    MemoryStatus(i64, &'static str),
    MemoryForgotten(i64),
    /// Vuelve a poner una versión anterior de una nota (id de la versión).
    MemoryRestoreVersion(i64),
    /// Abre un agente: (id, reanudar la última sesión).
    OpenAgent(String, bool),
    /// Abre Claude Code con su extensión de Chrome y continúa la última conversación.
    OpenClaudeChrome(String),
    /// Clic en un agente: (id, sesión nueva). Ver `Workspace::agent_click`.
    AgentClick(String, bool),
    /// Lleva a una terminal del proyecto activo.
    GoToPanel(crate::layout::PanelId),
    /// Marca (o desmarca) un hilo del proyecto activo como no leído.
    ToggleUnread(crate::layout::PanelId),
    /// Elige la cuenta del agente en el proyecto activo: (programa, id de cuenta).
    UseAccount(String, i64),
    AccountAdd(String),
    AccountRename(String, i64, String),
    AccountDelete(String, i64),
    /// Abre el agente en esa cuenta para iniciar sesión.
    AccountLogin(String, i64),
    /// Sigue la conversación de una terminal de agente con otra cuenta: (terminal, cuenta).
    Handoff(crate::layout::PanelId, i64),
    /// Sigue en otro agente la última conversación de uno: (origen, destino).
    AgentHandoff(String, String),
    OpenDefaultAgent,
    DetectAgents,
    GuardRun,
    /// «Revisar cambios»: Guard del commit con la revisión con IA, aunque no se pida.
    GuardReview,
    /// «Juicio»: lo mismo con dos jueces a ciegas (plan #49).
    GuardJudgment,
    GuardCancel,
    GuardStage(Stage),
    GuardDiff,
    GuardCommit,
    CreateRules,
    /// Abre (o cierra con None) el formulario para omitir una regla: (regla, etiqueta).
    GuardAllowForm(Option<(String, String)>),
    /// Lo mismo para una validación del historial: (regla, etiqueta, etapa, candidato, rama).
    GuardAllowStored(String, String, Stage, String, String),
    GuardAllow,
    /// Exporta un reporte: el de la ejecución actual (None) o uno del historial.
    GuardExport(Option<i64>),
    HooksInstall,
    HooksUninstall,
    /// Abre (true) o cierra el formulario del pull request.
    PrForm(bool),
    PrCreate,
}

pub struct App {
    workspaces: Vec<Workspace>,
    /// Workspace visible; `None` = pantalla de inicio.
    active: Option<usize>,
    store: Option<Store>,
    settings: Settings,
    sidebar: bool,
    /// Ancho que el usuario dejó al cajón derecho.
    drawer_width: f32,
    /// Autoguardar el archivo que se edita (Ajustes, General).
    autosave: bool,
    /// Lista de terminales de un panel abajo, como fila de pestañas (Ajustes, General); si no,
    /// a la derecha.
    tabs_below: bool,
    /// Mantener el equipo despierto mientras un agente trabaja (Ajustes, General; plan #348).
    keep_awake_on: bool,
    keep_awake: forge_core::keep_awake::KeepAwake<Box<dyn forge_core::keep_awake::Inhibitor>>,
    keep_awake_checked: Option<Instant>,
    error: Option<String>,
    /// Dónde se guardan las claves de las cuentas con API (el llavero; las pruebas, memoria).
    secrets: Arc<dyn forge_core::secrets::SecretStore>,
    /// Formulario abierto de «Añadir modelo por API» (Ajustes → Cuentas).
    api_form: Option<settings::ApiForm>,
    title: String,
    last_save: Instant,
    picker: Option<Receiver<Option<PathBuf>>>,
    /// Agentes encontrados en el PATH del usuario (programa → ruta y versión).
    agents: Arc<Mutex<HashMap<String, agents::Detection>>>,
    detecting: Arc<AtomicBool>,
    /// Memoria (RSS) de los procesos del proyecto activo, refrescada en segundo plano.
    /// RAM de cada proyecto despierto (terminales, agentes y procesos).
    ram: Arc<Mutex<HashMap<PathBuf, u64>>>,
    ram_checked: Option<Instant>,
    /// Paleta de comandos (⌘K) abierta.
    palette: Option<palette::Palette>,
    /// Solicitudes de comandos peligrosos pendientes (las vigila un hilo).
    approvals: Arc<Mutex<Vec<forge_core::danger::Request>>>,
    approvals_dir: Option<PathBuf>,
    /// Última solicitud por la que se trajo la ventana al frente.
    approval_seen: Option<String>,
    /// Ideas generales (sin proyecto), en Inicio.
    general: crate::workspace::IdeasView,
    /// Proyectos de más a menos recientemente usados (⌃⌥Tab).
    mru: Vec<PathBuf>,
    /// ⌃⌥Tab con Ctrl aún pulsado: (orden de proyectos al empezar, posición actual).
    /// Al soltar Ctrl se olvida: el siguiente ⌃⌥Tab vuelve a alternar con el anterior.
    mru_cycle: Option<(Vec<PathBuf>, usize)>,
    /// Última vez que se buscaron fases ya fusionadas, y si esa búsqueda sigue en marcha
    /// (ver `ideas_tick`).
    merged_check: Instant,
    merging: Arc<AtomicBool>,
    /// Sincronización periódica de paneles de agente activos con agent_sessions.
    last_sessions_sync: Option<Instant>,
    /// Barra lateral con todos los proyectos (con muchos se compacta).
    show_all: bool,
    worktrees: worktrees_panel::WorktreesView,
    agent_rows: agent_rows::AgentRows,
    /// Secciones abiertas de la tarjeta del proyecto (`None`: aún sin leer del almacén).
    sidebar_sections: Option<HashSet<String>>,
    /// Notificaciones de macOS (desactivadas en tests).
    notifications: bool,
    /// Próxima búsqueda de actualizaciones (solo la app real; los tests no salen a la red).
    next_update_check: Option<Instant>,
    /// Barra de menús de macOS (solo la app real).
    menu: Option<menu::MenuBar>,
    /// Proyecto de la notificación en la que el usuario hizo clic.
    notification_click: Arc<Mutex<Option<PathBuf>>>,
    /// Ventana de Ajustes (⌘,) abierta.
    settings_open: bool,
    /// Formulario de Guard en Ajustes (se carga al abrirlo y se guarda solo).
    guard_form: Option<guard_form::GuardForm>,
    agents_form: Option<project_forms::AgentsForm>,
    routing_form: Option<project_forms::RoutingSettings>,
    processes_form: Option<project_forms::ProcessesForm>,
    /// Cómo avisa cada tipo de aviso (Ajustes → Avisos).
    alerts: notify::Alerts,
    /// Ancho de los botones de la derecha de la barra superior (fotograma anterior).
    toolbar_right: f32,
    /// Dónde acaban los semáforos de macOS (x); ahí empiezan los botones de la ventana.
    traffic_end: f32,
    /// Botón ☰ con los menús: fuera de macOS, que no tiene barra de menús nativa.
    menu_button: bool,
    /// Modelo escrito para los subagentes de Codex/Gemini (por carpeta), antes de aplicarlo.
    subagent_model: HashMap<String, String>,
    /// Forge mismo pidió cerrarse (reiniciar tras actualizar): la X no lo esconde.
    quitting: bool,
    /// Opciones elegidas en el botón ☰, para el próximo fotograma.
    menu_chosen: Vec<menu::MenuCmd>,
    /// Última lectura de la carpeta de eventos de los agentes.
    events_checked: Option<Instant>,
    /// Versión nueva publicada: (etiqueta, página para descargarla).
    update: Arc<Mutex<Option<update::Update>>>,
    /// Búsqueda por significado de Forge Memory: el modelo y el cálculo de vectores.
    semantic: semantic::Semantic,
    /// Paso de la bienvenida que se muestra (la primera vez, o desde ⌘K).
    welcome: Option<usize>,
    /// El diálogo «Nuevo agente» abierto.
    new_agent: Option<new_agent::NewAgent>,
}

impl App {
    pub fn new(
        ctx: &egui::Context,
        settings: Settings,
        error: Option<String>,
        open: Option<PathBuf>,
    ) -> Self {
        let store = Store::default_path()
            .ok_or_else(|| tr!("no se encontró $HOME").to_string())
            .and_then(|p| Store::open(&p));
        let mut app = Self::with_store(ctx, settings, error, open, store);
        app.notifications = true; // solo la app real (los tests no notifican)
        app.menu = menu::MenuBar::install(ctx);
        app.next_update_check = Some(Instant::now()); // al abrir, y luego cada pocas horas
        // Primera vez: bienvenida.
        if app.db(|s| s.setting("welcomed")).flatten().is_none() {
            app.welcome = Some(0);
        }
        app.alerts = notify::Alerts::load(app.store.as_ref());
        app
    }

    /// Como `new`, con la base de datos indicada (los tests usan una en memoria).
    pub fn with_store(
        ctx: &egui::Context,
        settings: Settings,
        error: Option<String>,
        open: Option<PathBuf>,
        store: Result<Store, String>,
    ) -> Self {
        let mut app = Self {
            workspaces: Vec::new(),
            active: None,
            store: None,
            settings,
            sidebar: true,
            drawer_width: GUARD_WIDTH,
            autosave: true,
            tabs_below: false,
            keep_awake_on: false,
            keep_awake: keep_awake::new(),
            keep_awake_checked: None,
            error,
            secrets: Arc::new(forge_core::secrets::Keychain),
            api_form: None,
            title: String::new(),
            last_save: Instant::now(),
            picker: None,
            agents: Arc::default(),
            detecting: Arc::default(),
            ram: Arc::default(),
            ram_checked: None,
            palette: None,
            welcome: None,
            new_agent: None,
            update: Arc::default(),
            semantic: semantic::Semantic::new(),
            events_checked: None,
            // Fuera de macOS no hay semáforos: los botones van pegados al borde.
            traffic_end: if cfg!(target_os = "macos") { 72.0 } else { 0.0 },
            toolbar_right: 0.0,
            settings_open: false,
            guard_form: None,
            agents_form: None,
            routing_form: None,
            processes_form: None,
            alerts: notify::Alerts::default(),
            notifications: false,
            next_update_check: None,
            menu: None,
            menu_button: !cfg!(target_os = "macos"),
            menu_chosen: Vec::new(),
            notification_click: Arc::default(),
            mru: Vec::new(),
            mru_cycle: None,
            quitting: false,
            subagent_model: HashMap::new(),
            merged_check: Instant::now(),
            merging: Arc::default(),
            show_all: false,
            worktrees: Default::default(),
            agent_rows: Default::default(),
            sidebar_sections: None,
            general: crate::workspace::IdeasView {
                dirty: true,
                ..Default::default()
            },
            approvals: Arc::default(),
            approvals_dir: None,
            approval_seen: None,
            last_sessions_sync: None,
        };
        if let Some(dir) = crate::terminal::SHELL_ENV
            .get()
            .and_then(|env| env.get("FORGE_APPROVALS"))
        {
            app.watch_approvals(ctx, PathBuf::from(dir));
        }
        match store {
            Ok(store) => app.store = Some(store),
            Err(e) => app.error = Some(tr!("{e} (los workspaces no se guardarán)", e = e)),
        }

        // Restaura los proyectos que estaban abiertos al cerrar.
        let open_before = app.db(|s| s.open_projects()).unwrap_or_default();
        for path in open_before {
            if path.is_dir() {
                // Dormidos: solo se despierta el activo (y los demás al entrar en ellos).
                app.open_project_as(ctx, &path, false);
            } else {
                app.db(|s| s.set_closed(&path));
            }
        }
        if let Some(w) = app
            .db(|s| s.setting("drawer_width"))
            .flatten()
            .and_then(|v| v.parse::<f32>().ok())
            .filter(|w| w.is_finite())
        {
            app.drawer_width = w.max(DRAWER_MIN);
        }
        // Encendido salvo que alguien lo apagara (se guarda vacío): también en las instalaciones
        // que nunca tocaron el ajuste, de cuando venía apagado.
        app.autosave = app.db(|s| s.setting("autosave")).flatten().as_deref() != Some("");
        app.keep_awake_on = app.db(|s| s.setting("keep_awake")).flatten().as_deref() == Some("1");
        app.tabs_below =
            app.db(|s| s.setting("terminal_tabs")).flatten().as_deref() == Some("bottom");
        let active = app.db(|s| s.setting("active")).flatten();
        app.active = active.and_then(|a| {
            app.workspaces
                .iter()
                .position(|w| w.project.path == Path::new(&a))
        });
        if let Some(path) = open {
            app.open_project(ctx, &path);
        }
        app.detect_agents(ctx, false);
        app
    }

    /// Cuentas de los agentes y las elegidas en un proyecto (programa → id).
    fn account_state(&mut self, project: &Path) -> (Vec<Account>, HashMap<String, i64>) {
        let Some(store) = self.store.as_ref() else {
            return Default::default();
        };
        let accounts = store.all_accounts();
        let chosen = ["claude", "codex", "gemini"]
            .into_iter()
            .map(|p| (p.to_string(), store.project_account(project, p).id))
            .collect();
        (accounts, chosen)
    }

    /// Modelo y esfuerzo de la cuenta elegida para cada agente en un proyecto.
    fn launch_state(&self, project: &Path) -> HashMap<String, (String, String)> {
        let Some(store) = self.store.as_ref() else {
            return HashMap::new();
        };
        ["claude", "codex"]
            .into_iter()
            .map(|p| {
                let account = store.project_account(project, p);
                (p.to_string(), store.account_launch_for(&account, project))
            })
            .collect()
    }

    /// Modos de trabajo de un proyecto: «Primero pregunta» (general), «Primero el test»
    /// (general o del proyecto) y Forge Jev (general).
    pub(super) fn modes(&self, project: &Path) -> forge_core::mcp::Modes {
        forge_core::mcp::Modes {
            ask_first: self.settings.ask_first,
            tests_first: self.store.as_ref().is_some_and(|s| s.tests_first(project)),
            jev_chores: self.store.as_ref().is_some_and(|s| s.jev_chores()),
        }
    }

    /// El agente que el usuario eligió por defecto para todos los proyectos (programa).
    pub(super) fn preferred_agent(&self) -> String {
        self.store
            .as_ref()
            .map(|s| s.preferred_agent())
            .unwrap_or_default()
    }

    /// Reparte a cada proyecto sus cuentas, el modelo y esfuerzo de sus agentes y sus
    /// modos de trabajo.
    fn sync_accounts(&mut self) {
        // El shell de las terminales que se abran a partir de ahora.
        let shell = self.store.as_ref().map(|s| s.shell()).unwrap_or_default();
        crate::terminal::set_shell(&shell);
        for i in 0..self.workspaces.len() {
            let path = self.workspaces[i].project.path.clone();
            let modes = self.modes(&path);
            self.workspaces[i].set_modes(modes);
            let advisor = self.store.as_ref().is_some_and(|s| s.advisor());
            self.workspaces[i].set_advisor(advisor);
            let accept = self.store.as_ref().is_some_and(|s| s.accept_edits());
            self.workspaces[i].set_accept_edits(accept);
            self.workspaces[i].set_secrets(self.secrets.clone());
            let (accounts, chosen) = self.account_state(&path);
            let launch = self.launch_state(&path);
            self.workspaces[i].set_accounts(accounts, chosen);
            self.workspaces[i].set_launch(launch);
        }
    }

    /// Ejecuta una operación sobre la base de datos y convierte el error en aviso.
    fn db<T>(&mut self, f: impl FnOnce(&Store) -> Result<T, String>) -> Option<T> {
        let result = f(self.store.as_ref()?);
        result.map_err(|e| self.error = Some(e)).ok()
    }

    fn open_project(&mut self, ctx: &egui::Context, path: &Path) {
        self.open_project_as(ctx, path, true);
    }

    /// Abre un proyecto; dormido (`awake = false`) solo aparece en la lista hasta usarlo.
    fn open_project_as(&mut self, ctx: &egui::Context, path: &Path, awake: bool) {
        let path = forge_core::canonical(path);
        if let Some(i) = self.workspaces.iter().position(|w| w.project.path == path) {
            self.active = Some(i);
            return;
        }
        if !path.is_dir() {
            self.error = Some(tr!("{p0} no es una carpeta", p0 = path.display()));
            return;
        }
        // Configuración inválida: se abre igual con valores por defecto y se avisa.
        let project = Project::load(&path).unwrap_or_else(|e| {
            self.error = Some(e);
            Project {
                path: path.clone(),
                config: Default::default(),
                agents: forge_core::agents::builtins(),
            }
        });
        let saved = self.db(|s| s.workspace(&path)).flatten();
        let name = project.name();
        self.db(|s| s.touch(&path, &name));
        let mut ws = Workspace::asleep(project, saved);
        ws.set_modes(self.modes(&path));
        let (accounts, chosen) = self.account_state(&path);
        ws.set_accounts(accounts, chosen);
        ws.set_launch(self.launch_state(&path));
        if !awake {
            self.workspaces.push(ws);
            return;
        }
        if slow_on_wsl(&path, crate::is_wsl()) {
            self.error = Some(tr!(
                "{p0} está en un disco de Windows: Git y los tests irán lentos. Mejor dentro de WSL (p. ej. ~/proyectos).",
                p0 = path.display()
            ));
        }
        ws.wake(ctx);
        self.workspaces.push(ws);
        self.active = Some(self.workspaces.len() - 1);
        self.save();
        self.detect_agents(ctx, false);
    }

    /// Detecta en segundo plano los agentes de todos los proyectos abiertos (solo los que
    /// falten, salvo `force`).
    fn detect_agents(&self, ctx: &egui::Context, force: bool) {
        let known = self.agents.lock().unwrap().clone();
        let mut programs: Vec<String> = agents::builtins()
            .iter()
            .chain(self.workspaces.iter().flat_map(|w| &w.project.agents))
            .map(|a| a.program().to_string())
            .filter(|p| force || !known.contains_key(p))
            .collect();
        programs.sort();
        programs.dedup();
        if programs.is_empty() || self.detecting.swap(true, Ordering::SeqCst) {
            return;
        }
        let (agents, detecting, ctx) = (self.agents.clone(), self.detecting.clone(), ctx.clone());
        std::thread::spawn(move || {
            let found = agents::detect(&programs);
            agents.lock().unwrap().extend(found);
            detecting.store(false, Ordering::SeqCst);
            ctx.request_repaint();
        });
    }

    /// Reordena la barra lateral; el activo sigue siendo el mismo proyecto.
    fn move_project(&mut self, from: usize, to: usize) {
        // Soltarlo después de sí mismo lo deja una posición antes.
        let to = if to > from { to - 1 } else { to };
        if to == from || from >= self.workspaces.len() {
            return;
        }
        let active = self.active.map(|a| self.workspaces[a].project.path.clone());
        let ws = self.workspaces.remove(from);
        self.workspaces.insert(to.min(self.workspaces.len()), ws);
        self.active = active.and_then(|p| self.workspaces.iter().position(|w| w.project.path == p));
        let order: Vec<_> = self
            .workspaces
            .iter()
            .map(|w| w.project.path.clone())
            .collect();
        self.db(|s| s.reorder_projects(&order));
    }

    fn close_project(&mut self, i: usize) {
        if i >= self.workspaces.len() {
            return;
        }
        self.save(); // el layout queda guardado para la próxima apertura
        let ws = self.workspaces.remove(i); // Drop mata sus shells.
        self.db(|s| s.set_closed(&ws.project.path));
        self.active = match self.active {
            _ if self.workspaces.is_empty() => None,
            Some(a) if a > i => Some(a - 1),
            Some(a) if a == i => Some(i.min(self.workspaces.len() - 1)),
            other => other,
        };
        self.save();
    }

    fn save(&mut self) {
        self.last_save = Instant::now();
        for ws in &mut self.workspaces {
            ws.save_history();
        }
        let states: Vec<_> = self
            .workspaces
            .iter()
            .map(|w| (w.project.path.clone(), w.saved_state()))
            .collect();
        for (i, (path, state)) in states.iter().enumerate() {
            if let Some(state) = state {
                self.db(|s| s.save_workspace(path, state, i));
            }
        }
        let active = self.active.map(|i| {
            self.workspaces[i]
                .project
                .path
                .to_string_lossy()
                .into_owned()
        });
        self.db(|s| s.set_setting("active", &active.unwrap_or_default()));
    }

    /// Selector nativo de carpetas en un hilo para no congelar los terminales.
    fn pick_folder(&mut self, ctx: &egui::Context) {
        if self.picker.is_some() {
            return;
        }
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            // ponytail: diálogo de macOS vía osascript; en Linux zenity (GNOME) o kdialog (KDE),
            // si no hay ninguno se escribe la ruta. En Windows, el explorador moderno (rfd).
            let prompt = tr!("Elige la carpeta del proyecto");
            #[cfg(windows)]
            let path = rfd::FileDialog::new().set_title(prompt).pick_folder();
            #[cfg(not(windows))]
            let path = {
                let output = if cfg!(target_os = "macos") {
                    std::process::Command::new("osascript")
                        .args([
                            "-e",
                            &format!("POSIX path of (choose folder with prompt \"{prompt}\")"),
                        ])
                        .output()
                } else {
                    std::process::Command::new("zenity")
                        .args(["--file-selection", "--directory", "--title", prompt])
                        .output()
                        .or_else(|_| {
                            std::process::Command::new("kdialog")
                                .args(["--getexistingdirectory", ".", "--title", prompt])
                                .output()
                        })
                };
                output
                    .ok()
                    .filter(|o| o.status.success())
                    .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()))
            };
            let _ = tx.send(path);
            ctx.request_repaint();
        });
        self.picker = Some(rx);
    }
    /// Abre la búsqueda del archivo abierto si ⌘F le toca a él: está en modo edición y tiene el
    /// foco (el editor o su cuadro), o las terminales están escondidas. Si no, ⌘F es de la terminal.
    fn editor_find(&mut self, ctx: &egui::Context) -> bool {
        let Some(ws) = self.active.and_then(|i| self.workspaces.get_mut(i)) else {
            return false;
        };
        let hidden = ws.files.terminal_hidden;
        let Some(v) = ws.files.viewer.as_mut().filter(|v| {
            ws.files.open
                && v.is_text()
                && v.message.is_none()
                && v.mode == files_panel::ViewMode::Edit
        }) else {
            return false;
        };
        let focused = ctx.memory(|m| m.focused());
        if !hidden
            && focused != Some(files_panel::editor_id(&v.path))
            && focused != Some(files_panel::find_box_id())
        {
            return false;
        }
        v.find.get_or_insert_with(Default::default).focus = true;
        true
    }
    /// Aplica una acción de atajo (o elegida en la paleta).
    fn handle_action(
        &mut self,
        ctx: &egui::Context,
        action: Action,
        cmds: &mut Vec<UiCmd>,
        ws_actions: &mut Vec<WsAction>,
    ) {
        // ⌘F con el foco en el archivo abierto (o con la terminal escondida) busca en él.
        if action == Action::Ws(WsAction::Find) && self.editor_find(ctx) {
            return;
        }
        let font_size = &mut self.settings.font_size;
        match action {
            Action::Ws(a) => ws_actions.push(a),
            Action::FontBigger => *font_size = (*font_size + 1.0).min(48.0),
            Action::FontSmaller => *font_size = (*font_size - 1.0).max(8.0),
            Action::FontReset => *font_size = load_settings().0.font_size,
            Action::Home => cmds.push(UiCmd::Home),
            Action::Switch(i) if i < self.workspaces.len() => cmds.push(UiCmd::Activate(i)),
            Action::Switch(_) => {}
            Action::OpenFolder => cmds.push(UiCmd::OpenFolder),
            Action::CloseProject => {
                if let Some(i) = self.active {
                    cmds.push(UiCmd::Close(i));
                }
            }
            Action::OpenInEditor => {
                if let Some(i) = self.active {
                    cmds.push(UiCmd::OpenInEditor(i, None));
                }
            }
            Action::ToggleSidebar => self.sidebar = !self.sidebar,
            Action::ToggleGuard => cmds.push(UiCmd::ToggleGuard),
            Action::OpenDefaultAgent => cmds.push(UiCmd::OpenDefaultAgent),
            Action::ToggleMemory => cmds.push(UiCmd::ToggleMemory),
            Action::ToggleIdeas => cmds.push(UiCmd::ToggleIdeas),
            Action::ToggleGit => cmds.push(UiCmd::ToggleGit),
            Action::ToggleTerminal => cmds.push(UiCmd::ToggleTerminal),
            Action::Settings => self.settings_open = !self.settings_open,
            Action::NextRecent => {
                if self.mru.len() < 2 {
                    return;
                }
                let (order, pos) = self.mru_cycle.get_or_insert_with(|| (self.mru.clone(), 0));
                *pos = (*pos + 1) % order.len();
                let target = order[*pos].clone();
                if let Some(i) = self
                    .workspaces
                    .iter()
                    .position(|w| w.project.path == target)
                {
                    cmds.push(UiCmd::Activate(i));
                }
            }
            Action::Palette => {
                if self.palette.take().is_none() {
                    self.open_palette();
                }
            }
        }
    }

    fn apply(&mut self, ctx: &egui::Context, cmd: UiCmd, area: Rect) {
        match cmd {
            UiCmd::Home => self.active = None,
            UiCmd::Update => self.run_update(ctx),
            UiCmd::CheckUpdates => self.check_updates(ctx, true),
            UiCmd::Activate(i) => self.active = Some(i),
            UiCmd::NewAgentOpen => self.open_new_agent(),
            UiCmd::NewAgentCreate => self.create_new_agent(ctx, area),
            UiCmd::Close(i) => self.close_project(i),
            UiCmd::MoveProject(from, to) => self.move_project(from, to),
            UiCmd::OpenInEditor(i, bundle) => {
                let Some(ws) = self.workspaces.get(i) else {
                    return;
                };
                let editors = editors::installed();
                let bundle =
                    bundle.or(editors::preferred(self.store.as_ref(), editors).map(|e| e.1));
                let Some(bundle) = bundle else {
                    self.error = Some(
                        tr!("No hay ningún editor instalado (VS Code, Cursor, Antigravity, Zed…)")
                            .into(),
                    );
                    return;
                };
                if let Err(e) = editors::open(self.store.as_ref(), bundle, &ws.project.root()) {
                    self.error = Some(e);
                }
            }
            UiCmd::OpenSettings => self.settings_open = true,
            UiCmd::CloseSettings => self.settings_open = false,
            UiCmd::OpenSettingsTab(tab) => {
                settings::show_tab(ctx, tab);
                self.settings_open = true;
            }
            UiCmd::OpenPalette => self.open_palette(),
            UiCmd::ShowWelcome => self.welcome = Some(0),
            UiCmd::EditFile(name) => {
                let Some(i) = self.active else { return };
                let project = &self.workspaces[i].project;
                let file = project.path.join(".forge").join(name);
                // Si no existe, se crea con su plantilla comentada (nunca vacío).
                if !file.exists() {
                    let _ = std::fs::create_dir_all(file.parent().unwrap_or(&file));
                    let created = match name {
                        "project.toml" => project.write_template(),
                        "rules.toml" => guard::write_template(&project.path),
                        "routing.toml" => forge_core::router::write_template(&project.path),
                        "agents.toml" => {
                            std::fs::write(&file, agents::template()).map_err(|e| e.to_string())
                        }
                        _ => std::fs::write(&file, "").map_err(|e| e.to_string()),
                    };
                    if let Err(e) = created {
                        self.error = Some(e);
                        return;
                    }
                }
                if let Err(e) = crate::launch(
                    crate::open_command()
                        .args(cfg!(target_os = "macos").then_some("-t"))
                        .arg(&file),
                ) {
                    self.error = Some(e.to_string());
                }
            }
            UiCmd::SetLang(lang) => {
                forge_core::i18n::set_lang(lang);
                self.db(|s| s.set_setting("language", lang.code()));
                // La barra de menús, en el idioma nuevo.
                if self.menu.is_some() {
                    self.menu = menu::MenuBar::install(ctx);
                }
            }
            UiCmd::Sleep(i) => {
                self.save();
                if let Some(ws) = self.workspaces.get_mut(i) {
                    ws.sleep();
                }
                if self.active == Some(i) {
                    self.active = None;
                }
            }
            UiCmd::OpenFolder => self.pick_folder(ctx),
            UiCmd::Open(path) => self.open_project(ctx, &path),
            UiCmd::Forget(path) => {
                self.db(|s| s.remove(&path));
            }
            UiCmd::OpenAgent(id, resume) => {
                if let Some(ws) = self.active.map(|i| &mut self.workspaces[i]) {
                    ws.open_agent(ctx, &id, resume, area);
                }
            }
            UiCmd::OpenClaudeChrome(id) => {
                if let Some(ws) = self.active.map(|i| &mut self.workspaces[i]) {
                    ws.open_claude_in_chrome(ctx, &id, area);
                }
            }
            UiCmd::AgentClick(id, new) => {
                if let Some(ws) = self.active.map(|i| &mut self.workspaces[i]) {
                    ws.agent_click(ctx, &id, new, area);
                }
            }
            UiCmd::UseAccount(program, id) => {
                if let Some(path) = self.active.map(|i| self.workspaces[i].project.path.clone()) {
                    self.db(|s| s.set_project_account(&path, &program, id));
                    self.sync_accounts();
                }
            }
            UiCmd::AccountAdd(program) => {
                let n = self.db(|s| Ok(s.accounts(&program).len())).unwrap_or(1) + 1;
                self.db(|s| s.add_account(&program, &tr!("Cuenta {n}", n = n)));
                self.sync_accounts();
            }
            UiCmd::AccountRename(program, id, name) => {
                self.db(|s| s.rename_account(&program, id, &name));
                self.sync_accounts();
            }
            UiCmd::AccountDelete(program, id) => {
                if self
                    .workspaces
                    .iter()
                    .any(|w| w.account_in_use(&program, id))
                {
                    self.error =
                        Some(tr!("Cierra antes las terminales que usan esa cuenta.").into());
                } else {
                    // Una cuenta con clave de API se lleva su clave del llavero.
                    let secret = self.store.as_ref().and_then(|s| {
                        s.accounts(&program)
                            .into_iter()
                            .find(|a| a.id == id && a.is_api())
                            .map(|a| a.secret_id())
                    });
                    if self.db(|s| s.delete_account(&program, id)).is_some()
                        && let Some(secret) = secret
                    {
                        let _ = self.secrets.delete(&secret);
                    }
                    self.sync_accounts();
                }
            }
            UiCmd::Handoff(panel, account) => {
                if let Some(i) = self.active
                    && let Some(program) = self.workspaces[i].panel_program(panel)
                {
                    let path = self.workspaces[i].project.path.clone();
                    self.db(|s| s.set_project_account(&path, &program, account));
                    self.sync_accounts();
                    if let Err(e) = self.workspaces[i].handoff(ctx, panel) {
                        self.error = Some(e);
                    }
                }
            }
            UiCmd::AgentHandoff(from, to) => {
                if let Some(i) = self.active
                    && let Err(e) = self.workspaces[i].handoff_agent(ctx, &from, &to, area)
                {
                    self.error = Some(e);
                }
            }
            UiCmd::AccountLogin(program, id) => {
                if let Some(i) = self.active {
                    let path = self.workspaces[i].project.path.clone();
                    self.db(|s| s.set_project_account(&path, &program, id));
                    self.sync_accounts();
                    self.settings_open = false;
                    self.workspaces[i].login(ctx, &program, area);
                }
            }
            UiCmd::GoToPanel(panel) => {
                if let Some(ws) = self.active.map(|i| &mut self.workspaces[i]) {
                    ws.go_to_panel(panel);
                    ws.unread.remove(&panel); // al volver a él, queda leído
                }
            }
            UiCmd::ToggleUnread(panel) => {
                if let Some(ws) = self.active.map(|i| &mut self.workspaces[i])
                    && !ws.unread.remove(&panel)
                {
                    ws.unread.insert(panel);
                }
            }
            UiCmd::FilesSendComments => {
                let detected = self.agents.lock().map(|d| d.clone()).unwrap_or_default();
                let preferred = self.preferred_agent();
                if let Some(ws) = self.active.map(|i| &mut self.workspaces[i]) {
                    // El agente enfocado; si no hay, el de siempre del proyecto.
                    let id = ws.focused_agent().or_else(|| {
                        agents::default_agent_with(&ws.project.agents, &detected, &preferred)
                            .map(|a| a.id.clone())
                    });
                    let prompt = ws
                        .files
                        .viewer
                        .as_ref()
                        .filter(|v| !v.comments.is_empty())
                        .map(|v| {
                            let list: Vec<(String, String)> = v
                                .comments
                                .iter()
                                .map(|(_, line, text)| (line.clone(), text.clone()))
                                .collect();
                            forge_core::files::review_prompt(&v.path, &list)
                        });
                    if let (Some(id), Some(prompt)) = (id, prompt) {
                        ws.files.terminal_hidden = false; // que se vea a quién se le escribe
                        ws.ask_agent(ctx, &id, &prompt, area);
                        if let Some(v) = ws.files.viewer.as_mut() {
                            v.comments.clear();
                        }
                    }
                }
            }
            UiCmd::DetectAgents => self.detect_agents(ctx, true),
            UiCmd::ToggleFiles => {
                if let Some(ws) = self.active.map(|i| &mut self.workspaces[i]) {
                    ws.files.open = !ws.files.open;
                    ws.files.dirty = true;
                    if ws.files.open {
                        ws.guard.open = false;
                        ws.memory.open = false;
                        ws.ideas.open = false;
                        ws.git.open = false;
                    }
                }
            }
            UiCmd::FilesToggleDir(_)
            | UiCmd::FilesTrashAsk(_)
            | UiCmd::FilesTrash(..)
            | UiCmd::FilesOpen(_)
            | UiCmd::FilesCloseViewer
            | UiCmd::FilesCloseTab(_)
            | UiCmd::FilesDiscard
            | UiCmd::FilesKeepEditing
            | UiCmd::FilesMode(_)
            | UiCmd::ToggleTerminal
            | UiCmd::FilesReveal(_)
            | UiCmd::FilesOpenTerminal(_)
            | UiCmd::FilesNewItem(..)
            | UiCmd::FilesCreate(..)
            | UiCmd::FilesCancelNew
            | UiCmd::FilesRenameStart(_)
            | UiCmd::FilesRename(..)
            | UiCmd::FilesCancelRename
            | UiCmd::FilesSave => self.apply_files(ctx, cmd),
            UiCmd::ToggleGit => {
                if let Some(ws) = self.active.map(|i| &mut self.workspaces[i]) {
                    ws.git.open = !ws.git.open;
                    ws.git.dirty = true;
                    if ws.git.open {
                        ws.guard.open = false;
                        ws.memory.open = false;
                        ws.ideas.open = false;
                        ws.files.open = false;
                    }
                }
            }
            UiCmd::GitStage(_)
            | UiCmd::GitUnstage(_)
            | UiCmd::GitDiscardAsk(_)
            | UiCmd::GitDiscard(_)
            | UiCmd::GitSwitch(_)
            | UiCmd::GitNewBranch(_)
            | UiCmd::GitNewBranchCancel
            | UiCmd::GitDiff(..)
            | UiCmd::GitRun(_)
            | UiCmd::GitCommit => self.apply_git(ctx, cmd, area),
            UiCmd::ToggleIdeas | UiCmd::NewIdea => match self.active {
                Some(i) => {
                    let ws = &mut self.workspaces[i];
                    let new = matches!(cmd, UiCmd::NewIdea);
                    ws.ideas.open = new || !ws.ideas.open;
                    ws.ideas.focus = new;
                    ws.ideas.dirty = true;
                    if ws.ideas.open {
                        ws.guard.open = false;
                        ws.memory.open = false;
                        ws.git.open = false;
                        ws.files.open = false;
                    }
                }
                None => self.general.focus = true,
            },
            UiCmd::IdeaAdd(_)
            | UiCmd::IdeaSet(..)
            | UiCmd::IdeaEdit(..)
            | UiCmd::IdeaSave(_)
            | UiCmd::IdeaDelete(..)
            | UiCmd::PhaseSet(..)
            | UiCmd::TaskToggle(..)
            | UiCmd::PhaseAdd(..)
            | UiCmd::CommentSet(..)
            | UiCmd::CommentDelete(..)
            | UiCmd::CommentOutcome(..)
            | UiCmd::LearnOpen(..)
            | UiCmd::LearnSave(..)
            | UiCmd::LearnDiscard(..)
            | UiCmd::LearnClose(..) => self.apply_idea(cmd),
            UiCmd::PlanWithAgent(id) => self.plan_with_agent(ctx, id, area),
            UiCmd::ContinuePhase(id, phase) => self.continue_phase(id, phase),
            UiCmd::ReviewPhase(id, phase, agent) => self.review_phase(ctx, id, phase, &agent, area),
            UiCmd::ReviewOfferPick(plan, phase, agent) => {
                if let Some(i) = self.active {
                    let id = forge_core::cross_review::offer_id(plan, &phase);
                    self.workspaces[i].ideas.picked.insert(id, agent);
                }
            }
            UiCmd::ReviewOfferDismiss(plan, phase) => {
                if let Some(i) = self.active {
                    let path = self.workspaces[i].project.path.clone();
                    self.db(|s| forge_core::cross_review::dismiss(s, &path, plan, &phase));
                    let id = forge_core::cross_review::offer_id(plan, &phase);
                    self.workspaces[i].ideas.dismissed.insert(id);
                }
            }
            UiCmd::FixPhase(id, phase, agent) => self.fix_phase(ctx, id, phase, &agent, area),
            UiCmd::LaunchParallel(id, phases, agent) => {
                self.launch_parallel(ctx, id, &phases, &agent, area)
            }
            UiCmd::ToggleMemory
            | UiCmd::NewNote
            | UiCmd::MemorySave
            | UiCmd::MemoryDelete(_)
            | UiCmd::MemoryStatus(..)
            | UiCmd::MemoryForgotten(_)
            | UiCmd::MemoryRestoreVersion(_) => {
                let Some(i) = self.active else { return };
                let path = self.workspaces[i].project.path.clone();
                match cmd {
                    UiCmd::ToggleMemory => {
                        let ws = &mut self.workspaces[i];
                        ws.memory.open = !ws.memory.open;
                        ws.memory.dirty = true;
                        if ws.memory.open {
                            ws.guard.open = false;
                            ws.ideas.open = false;
                            ws.git.open = false;
                            ws.files.open = false;
                        }
                    }
                    UiCmd::NewNote => {
                        let ws = &mut self.workspaces[i];
                        ws.memory.open = true;
                        ws.memory.dirty = true;
                        ws.guard.open = false;
                        ws.ideas.open = false;
                        ws.git.open = false;
                        ws.files.open = false;
                        ws.memory.form = Some(NoteForm {
                            kind: "decision".into(),
                            ..Default::default()
                        });
                    }
                    UiCmd::MemorySave => {
                        let Some(form) = self.workspaces[i].memory.form.take() else {
                            return;
                        };
                        if self
                            .db(|s| {
                                s.add_memory(
                                    &path,
                                    &form.kind,
                                    &form.title,
                                    &form.body,
                                    &form.tags,
                                    "usuario",
                                )
                            })
                            .is_none()
                        {
                            self.workspaces[i].memory.form = Some(form); // se conserva lo escrito
                        }
                        self.workspaces[i].memory.dirty = true;
                    }
                    UiCmd::MemoryDelete(id) => {
                        self.db(|s| s.delete_memory(&path, id));
                        self.workspaces[i].memory.dirty = true;
                    }
                    UiCmd::MemoryForgotten(id) => {
                        self.db(|s| s.note_memory_forgotten(id));
                        self.workspaces[i].memory.dirty = true;
                    }
                    UiCmd::MemoryRestoreVersion(version) => {
                        self.db(|s| s.restore_memory_version(&path, version));
                        self.workspaces[i].memory.dirty = true;
                    }
                    UiCmd::MemoryStatus(id, status) => {
                        self.db(|s| s.set_memory_status(&path, id, status, None));
                        self.workspaces[i].memory.dirty = true;
                    }
                    _ => {}
                }
            }
            UiCmd::OpenDefaultAgent => {
                let detected = self.agents.lock().unwrap().clone();
                let preferred = self.preferred_agent();
                if let Some(ws) = self.active.map(|i| &mut self.workspaces[i]) {
                    match agents::default_agent_with(&ws.project.agents, &detected, &preferred)
                        .map(|a| a.id.clone())
                    {
                        Some(id) => ws.agent_click(ctx, &id, false, area),
                        None => {
                            self.error = Some(
                                tr!(
                                    "No hay ningún agente instalado (Claude Code, Codex, OpenCode…)"
                                )
                                .into(),
                            )
                        }
                    }
                }
            }
            UiCmd::RunCommand(command) => {
                if let Some(ws) = self.active.map(|i| &mut self.workspaces[i]) {
                    ws.run_command(ctx, &command, area);
                }
            }
            UiCmd::CreateConfig | UiCmd::ResetLayout | UiCmd::ReloadConfig => {
                let Some(i) = self.active else { return };
                let ws = &mut self.workspaces[i];
                let result = match cmd {
                    UiCmd::CreateConfig => ws.project.write_template(),
                    UiCmd::ResetLayout => {
                        ws.reset_layout(ctx);
                        Ok(())
                    }
                    _ => Ok(()),
                };
                // Tras crear o recargar, se relee la configuración del disco.
                let reloaded = Project::load(&ws.project.path).map(|p| ws.set_project(p));
                if let Err(e) = result.and(reloaded) {
                    self.error = Some(e);
                }
            }
            UiCmd::ToggleGuard
            | UiCmd::GuardRun
            | UiCmd::GuardReview
            | UiCmd::GuardJudgment
            | UiCmd::GuardCancel
            | UiCmd::GuardStage(_)
            | UiCmd::GuardDiff
            | UiCmd::GuardCommit
            | UiCmd::CreateRules
            | UiCmd::GuardAllowForm(_)
            | UiCmd::GuardAllowStored(..)
            | UiCmd::GuardAllow
            | UiCmd::GuardExport(_)
            | UiCmd::HooksInstall
            | UiCmd::HooksUninstall
            | UiCmd::PrForm(_)
            | UiCmd::PrCreate => {
                let Some(i) = self.active else { return };
                let path = self.workspaces[i].project.path.clone();
                let exceptions = self.db(|s| s.exceptions(&path)).unwrap_or_default();
                let evidence = self.db(|s| s.evidence(&path)).unwrap_or_default();
                let month_spent = self.db(|s| s.month_spent(&path)).unwrap_or(0.0);
                let ws = &mut self.workspaces[i];
                match cmd {
                    UiCmd::ToggleGuard => {
                        ws.guard.open = !ws.guard.open;
                        // Al abrir, el historial se relee: trae lo validado desde la terminal.
                        ws.guard.history = None;
                        if ws.guard.open {
                            ws.memory.open = false;
                            ws.ideas.open = false;
                            ws.git.open = false;
                            ws.files.open = false;
                        }
                    }
                    UiCmd::GuardStage(stage) => {
                        ws.guard.stage = stage;
                        ws.guard.history = None;
                    }
                    UiCmd::GuardCancel => {
                        if let Some(run) = &ws.guard.run {
                            run.cancel();
                        }
                    }
                    c @ (UiCmd::GuardRun | UiCmd::GuardReview | UiCmd::GuardJudgment) => {
                        let judgment = matches!(c, UiCmd::GuardJudgment);
                        let review = judgment || matches!(c, UiCmd::GuardReview);
                        if review {
                            ws.guard.stage = Stage::Commit;
                        }
                        ws.guard.open = true;
                        ws.guard.pr = None; // el borrador era de la validación anterior
                        match Rules::load(&ws.project.path) {
                            Err(e) => ws.guard.error = Some(e),
                            Ok(rules) => {
                                ws.guard.error = None;
                                let repaint = ctx.clone();
                                let options = guard::RunOptions {
                                    env: ws.project.config.environment.clone(),
                                    exceptions,
                                    push_range: None,
                                    evidence,
                                    name: ws.project.name(),
                                    routing: forge_core::router::RouterConfig::load(
                                        &ws.project.path,
                                    )
                                    .map_err(|e| {
                                        ws.guard.notice = Some(tr!(
                                            "✕ {e} (revisiones con IA desactivadas)",
                                            e = e
                                        ))
                                    })
                                    .ok()
                                    .map(|mut c| {
                                        if judgment {
                                            c.review_depth =
                                                forge_core::reviewers::DepthMode::Judgment;
                                        }
                                        c
                                    }),
                                    month_spent,
                                    reviewers: forge_core::reviewers::load(&ws.project.path)
                                        .unwrap_or_else(|e| {
                                            ws.guard.notice = Some(format!("✕ {e}"));
                                            forge_core::reviewers::builtins()
                                        }),
                                };
                                ws.guard.saved = false;
                                ws.guard.alerted = false;
                                ws.guard.stale = false;
                                ws.guard.stale_rx = None;
                                ws.guard.stale_checked = None;
                                let mut rules = rules.unwrap_or_default();
                                if review {
                                    rules = rules.with_ai_review(Stage::Commit);
                                }
                                ws.guard.run = Some(guard::run(
                                    &ws.project.path,
                                    &ws.project.root(),
                                    rules,
                                    ws.guard.stage,
                                    options,
                                    move || repaint.request_repaint(),
                                ));
                            }
                        }
                    }
                    UiCmd::GuardDiff | UiCmd::GuardCommit => {
                        let Some(run) = &ws.guard.run else { return };
                        let (diff, unstaged) =
                            run.snapshot(|r| (r.diff_command.clone(), r.unstaged));
                        let (name, command) = match cmd {
                            UiCmd::GuardDiff => ("diff", diff),
                            _ if unstaged => ("commit", "git add -A && git commit".to_string()),
                            _ => ("commit", "git commit".to_string()),
                        };
                        let command = SavedCommand {
                            name: name.into(),
                            command,
                            working_directory: None,
                        };
                        ws.run_command(ctx, &command, area);
                    }
                    UiCmd::GuardAllowForm(form) => {
                        ws.guard.allow = form.map(|(rule, label)| AllowForm {
                            rule,
                            label,
                            reason: String::new(),
                            scope: guard::Scope::Commit,
                            target: None,
                        });
                    }
                    UiCmd::GuardAllowStored(rule, label, stage, candidate, branch) => {
                        ws.guard.allow = Some(AllowForm {
                            rule,
                            label,
                            reason: String::new(),
                            scope: guard::Scope::Commit,
                            target: Some((stage, candidate, branch)),
                        });
                    }
                    UiCmd::PrForm(false) => ws.guard.pr = None,
                    UiCmd::PrForm(true) => {
                        let Some(run) = &ws.guard.run else { return };
                        let report = run.snapshot(|r| r.report());
                        let draft = Rules::load(&ws.project.path)
                            .map(Option::unwrap_or_default)
                            .and_then(|rules| {
                                forge_core::pr::draft(&ws.project.path, &rules, &report)
                            });
                        match draft {
                            Ok(d) => ws.guard.pr = Some(d),
                            Err(e) => self.error = Some(e),
                        }
                    }
                    UiCmd::PrCreate => {
                        let Some(draft) = ws.guard.pr.take() else {
                            return;
                        };
                        match forge_core::pr::command(&ws.project.path, &draft) {
                            Ok(command) => {
                                let command = SavedCommand {
                                    name: tr!("pull request").into(),
                                    command,
                                    working_directory: None,
                                };
                                ws.run_command(ctx, &command, area);
                            }
                            Err(e) => {
                                ws.guard.pr = Some(draft); // se conserva lo escrito
                                self.error = Some(e);
                            }
                        }
                    }
                    UiCmd::GuardAllow => {
                        let Some(form) = ws.guard.allow.take() else {
                            return;
                        };
                        let stored = form.target.is_some();
                        let target = form.target.clone().or_else(|| {
                            ws.guard.run.as_ref().map(|run| {
                                run.snapshot(|r| (r.stage, r.candidate.clone(), r.branch.clone()))
                            })
                        });
                        let Some((stage, candidate, branch)) = target else {
                            return;
                        };
                        let repo = guard::repo_root(&path).unwrap_or_else(|_| path.clone());
                        let exception = guard::Exception {
                            id: 0,
                            rule: form.rule,
                            reason: form.reason.trim().to_string(),
                            scope: form.scope,
                            stage,
                            candidate,
                            branch,
                            user: guard::local_user(&repo),
                            created_at: store::now(),
                            revoked: false,
                        };
                        if self.db(|s| s.add_exception(&path, &exception)).is_some() {
                            if stored {
                                // De la terminal: vale para repetir ese mismo push o commit.
                                self.workspaces[i].guard.history = None;
                            } else {
                                // Se vuelve a evaluar para aplicar la excepción.
                                self.apply(ctx, UiCmd::GuardRun, area);
                            }
                        }
                        return;
                    }
                    UiCmd::GuardExport(id) => {
                        let report = match id {
                            None => ws
                                .guard
                                .run
                                .as_ref()
                                .map(|r| r.snapshot(guard::GuardRun::report)),
                            Some(id) => ws.guard.history.as_ref().and_then(|h| {
                                h.iter().find(|(v, _)| *v == id).map(|(_, r)| r.clone())
                            }),
                        };
                        if let Some(report) = report {
                            ws.guard.notice = Some(
                                export_report(&path, &report).unwrap_or_else(|e| format!("✕ {e}")),
                            );
                        }
                    }
                    UiCmd::HooksInstall | UiCmd::HooksUninstall => {
                        let result = match cmd {
                            UiCmd::HooksInstall => std::env::current_exe()
                                .map_err(|e| e.to_string())
                                .and_then(|exe| {
                                    hooks::install(&path, &forge_core::canonical(&exe))
                                }),
                            _ => hooks::uninstall(&path),
                        };
                        ws.guard.hooks = None;
                        ws.guard.notice =
                            Some(result.map_or_else(|e| format!("✕ {e}"), |r| r.join("\n")));
                    }
                    _ => {
                        if let Err(e) = guard::write_template(&ws.project.path) {
                            self.error = Some(e);
                        }
                    }
                }
            }
            UiCmd::EditConfig => {
                let Some(i) = self.active else { return };
                let file = self.workspaces[i].project.path.join(".forge/project.toml");
                // Editor de texto por defecto (en Linux, la app de los .toml).
                if let Err(e) = crate::launch(
                    crate::open_command()
                        .args(cfg!(target_os = "macos").then_some("-t"))
                        .arg(&file),
                ) {
                    self.error = Some(tr!(
                        "no se pudo abrir {p0}: {e}",
                        p0 = file.display(),
                        e = e
                    ));
                }
            }
            UiCmd::Start(_)
            | UiCmd::Stop(_)
            | UiCmd::Restart(_)
            | UiCmd::ShowProcess(_)
            | UiCmd::StartAll
            | UiCmd::StopAll => {
                let Some(i) = self.active else { return };
                let ws = &mut self.workspaces[i];
                let ids: Vec<String> = ws.processes.list.iter().map(|m| m.def.id.clone()).collect();
                match cmd {
                    UiCmd::Start(id) => ws.processes.start(ctx, &id),
                    UiCmd::Stop(id) => ws.processes.stop(&id),
                    UiCmd::Restart(id) => ws.processes.restart(ctx, &id),
                    UiCmd::ShowProcess(id) => ws.show_process(ctx, &id, area),
                    UiCmd::StartAll => ids.iter().for_each(|id| ws.processes.start(ctx, id)),
                    _ => ids.iter().for_each(|id| ws.processes.stop(id)),
                }
            }
        }
        self.save();
    }

    /// Sincroniza paneles de agente activos con la tabla `agent_sessions` de Forge y detecta colisiones de rama.
    fn agent_sessions_tick(&mut self) {
        let stale = self
            .last_sessions_sync
            .is_none_or(|t| t.elapsed() > Duration::from_secs(2));
        if !stale {
            return;
        }
        self.last_sessions_sync = Some(Instant::now());
        let app_pid = std::process::id();
        let Some(store) = self.store.as_ref() else {
            return;
        };

        for ws in &mut self.workspaces {
            // Desregistrar paneles cerrados o terminados
            for id in ws.take_closed_panels() {
                let sid = store::session_id_for_panel(app_pid, id);
                let _ = store.remove_agent_session(&sid);
            }

            // Registrar / latido de paneles con agente activo
            let branch = ws.branch();
            let panels = ws.active_agent_panels();
            if let Some(ref b) = branch {
                for (id, agent, pid) in &panels {
                    let sid = store::session_id_for_panel(app_pid, *id);
                    let _ = store.register_agent_session(&sid, &ws.project.path, b, agent, *pid);
                }

                // Colisiones de rama de cada panel (sin contarse a sí mismo).
                let conflicts = panels
                    .iter()
                    .filter_map(|(id, _, _)| {
                        let sid = store::session_id_for_panel(app_pid, *id);
                        let names = store.other_agents_on_branch(&ws.project.path, b, Some(&sid));
                        (!names.is_empty()).then_some((*id, names))
                    })
                    .collect();
                ws.set_branch_conflicts(conflicts);
            } else {
                ws.set_branch_conflicts(HashMap::new());
            }
        }
    }
}

/// Esconde Forge entero (como ⌘H): macOS lo vuelve a mostrar al activarlo desde el Dock.
#[cfg(all(target_os = "macos", not(test)))]
fn hide_app() {
    if let Some(mtm) = objc2::MainThreadMarker::new() {
        objc2_app_kit::NSApplication::sharedApplication(mtm).hide(None);
    }
}

impl eframe::App for App {
    // También corre con la ventana escondida: soltar a tiempo no puede depender de verla.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.agent_events_tick(ctx);
        self.keep_awake_tick(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let mut cmds = Vec::new();

        // macOS: la X esconde Forge (como ⌘H) y sigue corriendo con sus agentes; el Dock lo
        // vuelve a mostrar. ⌘Q sale (terminate: no pasa por aquí).
        if cfg!(target_os = "macos")
            && !self.quitting
            && ctx.input(|i| i.viewport().close_requested())
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            #[cfg(all(target_os = "macos", not(test)))]
            hide_app();
        }

        if let Some(picked) = self.picker.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.picker = None;
            if let Some(path) = picked {
                cmds.push(UiCmd::Open(path));
            }
        }
        // Carpetas arrastradas a la ventana.
        let (dropped, hovering) =
            ctx.input(|i| (i.raw.dropped_files.clone(), !i.raw.hovered_files.is_empty()));
        // Una carpeta abre su proyecto; archivos sueltos (una imagen para el agente) pegan su
        // ruta en la terminal enfocada, como Terminal.app.
        let (folders, files): (Vec<_>, Vec<_>) = dropped
            .iter()
            .map(|f| f.path().to_path_buf())
            .partition(|p| p.is_dir());
        let pasted = !files.is_empty()
            && self
                .active
                .is_some_and(|i| self.workspaces[i].attach_to_focus(&files));
        for path in folders {
            cmds.push(UiCmd::Open(path));
        }
        if !pasted {
            for path in files {
                cmds.push(UiCmd::Open(path.parent().unwrap_or(&path).to_path_buf()));
            }
        }

        // Los atajos se retiran de la cola para que no lleguen al shell. Con el diálogo «Nuevo
        // agente» abierto no actúan detrás de él (cerrarían o cambiarían lo que tiene debajo):
        // solo ⌘↩ sigue en la cola, para el diálogo.
        let dialog = self.new_agent.is_some();
        let actions = ctx.input_mut(|i| {
            let mut actions = Vec::new();
            i.events.retain(|event| match event {
                egui::Event::Key {
                    key,
                    pressed,
                    modifiers,
                    ..
                } if *key == Key::Tab && modifiers.ctrl && !modifiers.mac_cmd => {
                    if *pressed && !dialog {
                        // ⌃Tab / ⌃⇧Tab: terminal siguiente / anterior del panel, como las
                        // pestañas de un navegador; con ⌥ (⌃⌥Tab), el proyecto usado antes.
                        actions.push(if modifiers.alt {
                            Action::NextRecent
                        } else {
                            Action::Ws(WsAction::CycleTab(if modifiers.shift { -1 } else { 1 }))
                        });
                    }
                    false
                }
                egui::Event::Key {
                    key,
                    pressed,
                    modifiers,
                    ..
                } => match shortcut(*key, *modifiers) {
                    Some(_) if dialog => *key == Key::Enter,
                    Some(action) => {
                        if *pressed {
                            actions.push(action);
                        }
                        false
                    }
                    None => true,
                },
                _ => true,
            });
            actions
        });
        if !ctx.input(|i| i.modifiers.ctrl) {
            self.mru_cycle = None;
        }
        let mut ws_actions = Vec::new();
        for action in actions {
            self.handle_action(&ctx, action, &mut cmds, &mut ws_actions);
        }
        // Barra de menús de macOS (o botón ☰): sus opciones hacen lo mismo que el teclado.
        let chosen = self
            .menu
            .as_ref()
            .map(menu::MenuBar::poll)
            .unwrap_or_default()
            .into_iter()
            .chain(std::mem::take(&mut self.menu_chosen))
            .collect::<Vec<_>>();
        for cmd in chosen {
            match cmd {
                menu::MenuCmd::Action(action) => {
                    self.handle_action(&ctx, action, &mut cmds, &mut ws_actions)
                }
                menu::MenuCmd::CheckUpdates => cmds.push(UiCmd::CheckUpdates),
                menu::MenuCmd::Welcome => cmds.push(UiCmd::ShowWelcome),
            }
        }

        let full = ui.max_rect();
        match self.palette_ui(&ctx, full) {
            Some(palette::Run::Action(action)) => {
                self.handle_action(&ctx, action, &mut cmds, &mut ws_actions)
            }
            Some(palette::Run::Cmds(list)) => cmds.extend(list),
            None => {}
        }
        // Semáforos de macOS centrados en la barra superior (como Warp).
        #[cfg(not(target_os = "macos"))]
        let _ = frame;
        #[cfg(target_os = "macos")]
        if let Some(end) = crate::traffic_lights::center(frame, theme::TOOLBAR_HEIGHT as f64) {
            self.traffic_end = end;
        }
        // Barra superior a todo lo ancho; debajo, la barra lateral y el contenido.
        let (toolbar, below) = full.split_top_bottom_at_y(full.min.y + theme::TOOLBAR_HEIGHT);
        let side_width = if self.sidebar { SIDEBAR } else { 0.0 };
        let (side, content) = below.split_left_right_at_x(below.min.x + side_width);
        ui.painter().rect_filled(content, 0.0, theme::BG);
        let (mut area, status) =
            content.split_top_bottom_at_y(content.max.y - theme::STATUS_HEIGHT);
        // Arrastre de la ventana desde la barra superior (sus botones tienen prioridad).
        self.window_drag(ui, toolbar);
        if self.sidebar {
            ui.painter().rect_filled(side, 0.0, theme::SIDEBAR);
            theme::hairline(ui, side, true);
            self.sidebar(ui, side, &mut cmds);
        }
        self.toolbar(ui, toolbar, &mut cmds);
        self.window_buttons(ui);
        self.status_bar(ui, status);
        self.ram_tick(&ctx);
        // Panel Guard o Memoria a la derecha del workspace activo (uno a la vez).
        let mut terminals_hidden = false;
        // Con un archivo abierto: el espacio entero (para el divisor, que se pinta al final).
        let mut editor_rest: Option<Rect> = None;
        let mut save_width = false;
        if let Some(i) = self.active {
            let planner = self.planner(i).map(|(_, name)| name);
            let reviewers = self.reviewers(i);
            let launchers = self.launchers(i);
            let preferred = self.preferred_agent();
            let ws = &mut self.workspaces[i];
            ws.ideas.reviewers = reviewers;
            ws.ideas.launchers = launchers;
            // Los agentes que el dueño usa: los de sus terminales y el de serie.
            let mut in_use = ws.open_agents();
            if let Some(a) = ws.project.agents.iter().find(|a| a.program() == preferred)
                && !in_use.contains(&a.id)
            {
                in_use.push(a.id.clone());
            }
            ws.ideas.in_use = in_use;
            ws.files.autosave = self.autosave;
            ws.tabs_below = self.tabs_below;
            if ws.guard.open || ws.memory.open || ws.ideas.open || ws.git.open || ws.files.open {
                // Nunca más ancho que lo que deja un workspace usable, ni más estrecho que el mínimo.
                let max = (area.width() - WORKSPACE_MIN).max(DRAWER_MIN);
                let width = self.drawer_width.clamp(DRAWER_MIN, max);
                let (mut rest, drawer) = area.split_left_right_at_x(area.max.x - width);
                if ws.guard.open {
                    Self::guard_ui(ws, ui, drawer, &mut cmds);
                } else if ws.memory.open {
                    Self::memory_ui(ws, ui, drawer, &mut cmds);
                } else if ws.ideas.open {
                    let planner = planner.as_deref();
                    Self::ideas_ui(ws, Some(i), planner, ui, drawer, &mut cmds);
                } else if ws.files.open {
                    Self::files_ui(ws, ui, drawer, &mut cmds);
                    // El archivo abierto ocupa el espacio del workspace y las terminales quedan
                    // debajo (o escondidas), como en VS Code.
                    if ws.files.viewer.is_some() {
                        let (viewer, terminals) = Self::editor_split(ws, ui, rest, &mut cmds);
                        Self::files_viewer_ui(ws, ui, viewer, &mut cmds);
                        editor_rest = Some(rest);
                        match terminals {
                            Some(t) => rest = t,
                            None => terminals_hidden = true,
                        }
                    }
                } else {
                    Self::git_ui(ws, ui, drawer, &mut cmds);
                }
                // (Se registra al final: así queda por encima de lo que toca a ambos lados.)
                // Borde arrastrable, como el de VS Code.
                let grab = Rect::from_min_max(
                    egui::pos2(drawer.min.x - 3.0, drawer.min.y),
                    egui::pos2(drawer.min.x + 3.0, drawer.max.y),
                );
                let edge = ui.interact(grab, egui::Id::new("drawer-edge"), Sense::drag());
                if edge.hovered() || edge.dragged() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                }
                if let Some(pos) = edge.interact_pointer_pos().filter(|_| edge.dragged()) {
                    self.drawer_width = (area.max.x - pos.x).clamp(DRAWER_MIN, max);
                }
                save_width |= edge.drag_stopped();
                if edge.hovered() || edge.dragged() {
                    ui.painter().vline(
                        drawer.min.x,
                        drawer.y_range(),
                        egui::Stroke::new(1.0, theme::ACCENT),
                    );
                }
                area = rest;
            }
        }
        if save_width {
            let value = self.drawer_width.round().to_string();
            self.db(|s| s.set_setting("drawer_width", &value));
        }

        // Los procesos de todos los proyectos avanzan aunque no estén a la vista
        // (reinicio automático, paradas, puertos y health checks).
        let mut busy = false;
        for ws in &mut self.workspaces {
            busy |= ws.processes.tick(&ctx);
        }
        if busy {
            ctx.request_repaint_after(Duration::from_secs(1));
        }

        self.guard_tick(&ctx);
        self.ideas_tick();
        self.git_tick(&ctx);
        self.files_tick(&ctx);
        for ws in &mut self.workspaces {
            ws.refresh_attention();
        }
        self.notify_tick(&ctx);
        self.update_tick(&ctx);
        self.agent_sessions_tick();
        // Las ideas visibles se releen cada pocos segundos (los agentes escriben aparte).
        ctx.request_repaint_after(Duration::from_secs(2));

        match self.active {
            Some(i) => {
                let m = metrics(&ctx, &self.settings);
                let ws = &mut self.workspaces[i];
                ws.wake(&ctx);
                if ctx.input(|i| i.viewport().focused.unwrap_or(true)) {
                    ws.mark_seen();
                }
                let path = ws.project.path.clone();
                if self.mru.first() != Some(&path) {
                    self.mru.retain(|p| p != &path);
                    self.mru.insert(0, path);
                }
                let installed: Vec<String> = self
                    .agents
                    .lock()
                    .map(|d| {
                        d.iter()
                            .filter(|(_, v)| v.path.is_some())
                            .map(|(k, _)| k.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                let ws = &mut self.workspaces[i];
                ws.installed = installed;
                if !terminals_hidden {
                    ws.ui(
                        ui,
                        area,
                        &m,
                        &ws_actions,
                        self.palette.is_none() && !self.settings_open && self.welcome.is_none(),
                    );
                }
                // El divisor se registra después de las terminales para quedar por encima.
                if let Some(rest) = editor_rest.filter(|_| !terminals_hidden) {
                    Self::editor_divider(ws, ui, rest);
                }
                if let Some(e) = ws.error.take() {
                    self.error = Some(e);
                }
                if let Some((panel, account)) = ws.handoff_request.take() {
                    cmds.push(UiCmd::Handoff(panel, account));
                }
                if let Some((from, to)) = ws.agent_handoff_request.take() {
                    cmds.push(UiCmd::AgentHandoff(from, to));
                }
                // Sin terminales (cerraste la última) se abre una nueva: el proyecto se cierra
                // desde la barra lateral, no por accidente desde la esquina de un panel.
                if ws.is_empty() && !ws.is_dormant() {
                    ws.ensure_panel(ui.ctx());
                }
            }
            None => self.home(ui, area, &mut cmds),
        }

        if hovering {
            ui.painter()
                .rect_filled(full, 0.0, Color32::from_black_alpha(160));
            ui.painter().text(
                full.center(),
                egui::Align2::CENTER_CENTER,
                tr!("Suelta la carpeta para abrirla como proyecto"),
                FontId::proportional(20.0),
                Color32::WHITE,
            );
        }

        for cmd in cmds {
            self.apply(&ctx, cmd, area);
        }

        let title = self
            .active
            .map_or_else(|| "Forge".into(), |i| self.workspaces[i].title());
        if title != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }
        if self.last_save.elapsed() > SAVE_EVERY {
            self.save();
        }
        self.error_banner(ui, area);
        // Manito sobre cualquier control clicable (casillas, selectores, filas…) si nadie
        // eligió otro cursor; no en lo arrastrable (terminal, divisores, barra superior).
        let clickable = ctx.viewport(|v| {
            v.interact_widgets
                .hovered
                .iter()
                .copied()
                .collect::<Vec<_>>()
        });
        if ctx.output(|o| o.cursor_icon) == egui::CursorIcon::Default
            && clickable.into_iter().any(|id| {
                ctx.read_response(id).is_some_and(|r| {
                    r.enabled() && r.sense.senses_click() && !r.sense.senses_drag()
                })
            })
        {
            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        self.approvals_ui(&ctx);
        let mut from_settings = Vec::new();
        self.settings_ui(&ctx, area, &mut from_settings);
        self.welcome_ui(&ctx, &mut from_settings);
        self.new_agent_ui(&ctx, &mut from_settings);
        for cmd in from_settings {
            self.apply(&ctx, cmd, area);
        }
        // Con la paleta abierta, el resto de la ventana se atenúa (la paleta va encima).
        if self.palette.is_some() {
            ui.painter()
                .rect_filled(full, 0.0, Color32::from_black_alpha(150));
        }
        // Guardado periódico aunque no haya eventos.
        ctx.request_repaint_after(SAVE_EVERY);
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        theme::BG.to_normalized_gamma_f32()
    }

    fn on_exit(&mut self) {
        self.save();
        // Que otras sesiones no vean avisos de agentes que se cierran con la app.
        if let Some(store) = &self.store {
            let _ = store.remove_app_sessions(std::process::id());
        }
        for ws in &self.workspaces {
            ws.save_session_notes();
        }
    }
}

/// En WSL, ¿está el proyecto en un disco de Windows (`/mnt/c/…`)? Ahí Git y los tests van
/// mucho más lentos que en el disco de Linux.
fn slow_on_wsl(path: &Path, wsl: bool) -> bool {
    let mut parts = path
        .components()
        .skip(1)
        .map(|c| c.as_os_str().to_string_lossy());
    wsl && parts.next().as_deref() == Some("mnt")
        && parts
            .next()
            .is_some_and(|drive| drive.len() == 1 && drive.chars().all(|c| c.is_ascii_alphabetic()))
}

#[cfg(test)]
mod tests {
    #[test]
    fn wsl_projects_on_a_windows_drive_are_slow() {
        use std::path::Path;
        assert!(super::slow_on_wsl(Path::new("/mnt/c/Users/ana/app"), true));
        assert!(super::slow_on_wsl(Path::new("/mnt/d"), true));
        assert!(!super::slow_on_wsl(Path::new("/home/ana/app"), true));
        assert!(!super::slow_on_wsl(Path::new("/mnt/wsl/x"), true));
        assert!(!super::slow_on_wsl(
            Path::new("/mnt/c/Users/ana/app"),
            false
        ));
    }

    use super::*;

    #[test]
    fn shortcuts() {
        let shortcut = |k, m| shortcut_for(k, m, true);
        let cmd = Modifiers::MAC_CMD | Modifiers::COMMAND;
        assert_eq!(
            shortcut(Key::D, cmd),
            Some(Action::Ws(WsAction::Split(Dir::Row)))
        );
        assert_eq!(
            shortcut(Key::D, cmd | Modifiers::SHIFT),
            Some(Action::Ws(WsAction::Split(Dir::Column)))
        );
        assert_eq!(
            shortcut(Key::W, cmd | Modifiers::SHIFT),
            Some(Action::CloseProject)
        );
        assert_eq!(shortcut(Key::Num2, cmd), Some(Action::Switch(1)));
        assert_eq!(
            shortcut(Key::ArrowLeft, cmd | Modifiers::ALT),
            Some(Action::Ws(WsAction::Focus(Toward::Left)))
        );
        // ⌘← (inicio de línea) y Ctrl+D (EOF) siguen siendo del shell.
        assert_eq!(shortcut(Key::ArrowLeft, cmd), None);
        assert_eq!(shortcut(Key::D, Modifiers::CTRL), None);
    }

    #[test]
    fn pc_shortcuts() {
        // Fuera de macOS: ⌘ es Ctrl+Shift, ⌘⇧ es Ctrl+Alt y ⌘⌥ es Ctrl+Alt+Shift.
        let shortcut = |k, m| shortcut_for(k, m, false);
        let cmd = Modifiers::CTRL | Modifiers::SHIFT;
        let cmd_shift = Modifiers::CTRL | Modifiers::ALT;
        assert_eq!(
            shortcut(Key::D, cmd),
            Some(Action::Ws(WsAction::Split(Dir::Row)))
        );
        assert_eq!(
            shortcut(Key::D, cmd_shift),
            Some(Action::Ws(WsAction::Split(Dir::Column)))
        );
        assert_eq!(shortcut(Key::Num2, cmd), Some(Action::Switch(1)));
        assert_eq!(shortcut(Key::G, cmd), Some(Action::ToggleGuard));
        assert_eq!(shortcut(Key::G, cmd_shift), Some(Action::ToggleGit));
        assert_eq!(
            shortcut(Key::ArrowLeft, cmd | Modifiers::ALT),
            Some(Action::Ws(WsAction::Focus(Toward::Left)))
        );
        // Ctrl a secas sigue siendo del shell: EOF, borrar palabra, borrar línea.
        for key in [Key::D, Key::W, Key::K] {
            assert_eq!(shortcut(key, Modifiers::CTRL), None);
        }
        // Y ⌘ no existe en un PC.
        assert_eq!(shortcut(Key::K, Modifiers::MAC_CMD), None);
    }
}

#[cfg(test)]
mod e2e;
#[cfg(test)]
mod preview;
