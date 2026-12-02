// Tests de extremo a extremo de la interfaz: la app real (shells, Git, SQLite en memoria)
// manejada como lo haría el usuario, con atajos de teclado y clics sobre los controles
// por su nombre accesible. Sin GPU: corren en CI.
use super::*;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;

/// Los tests e2e abren shells de login reales (con el perfil del usuario): de uno en uno,
/// para que la suite no dependa de cuánto aguanta la máquina con todos a la vez.
fn serial() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

// ⌘ y ⌘⇧ en macOS; Ctrl+Shift y Ctrl+Alt en Linux y Windows (ver `command_mods`).
#[cfg(target_os = "macos")]
pub(super) const CMD: Modifiers = Modifiers {
    alt: false,
    ctrl: false,
    shift: false,
    mac_cmd: true,
    command: true,
};
#[cfg(target_os = "macos")]
const CMD_SHIFT: Modifiers = Modifiers { shift: true, ..CMD };
#[cfg(not(target_os = "macos"))]
pub(super) const CMD: Modifiers = Modifiers {
    alt: false,
    ctrl: true,
    shift: true,
    mac_cmd: false,
    command: true,
};
#[cfg(not(target_os = "macos"))]
const CMD_SHIFT: Modifiers = Modifiers {
    alt: true,
    shift: false,
    ..CMD
};

/// Repositorio Git temporal con un archivo preparado y un check que pasa.
fn project(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("forge-e2e-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".forge")).unwrap();
    let dir = forge_core::canonical(&dir);
    std::fs::write(
        dir.join(".forge/rules.toml"),
        "[commit]\nrequire_tests = true\n[[checks]]\nid = \"tests\"\nname = \"Tests\"\ncommand = \"true\"\n",
    )
    .unwrap();
    std::fs::write(dir.join("main.ts"), "export const x = 1;\n").unwrap();
    let ok = std::process::Command::new("sh")
        .args([
            "-c",
            "git init -q -b main && git config user.email t@t && git config user.name t && git add -A",
        ])
        .current_dir(&dir)
        .status()
        .unwrap()
        .success();
    assert!(ok);
    dir
}

/// Crea la rama `name` en el repositorio de `project()` sin tocar HEAD, el índice ni los
/// archivos: Forge solo revisa o corrige una fase cuya rama existe (plan #238).
fn with_branch(dir: &std::path::Path, name: &str) {
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let tree = git(&["write-tree"]);
    let commit = git(&["commit-tree", &tree, "-m", "base"]);
    git(&["branch", name, &commit]);
}

fn app(project: PathBuf) -> Harness<'static, App> {
    app_sized(project, [1280.0, 800.0])
}

/// Como `app`, con otro tamaño de ventana (para ver los paneles estrechos).
fn app_sized(project: PathBuf, size: [f32; 2]) -> Harness<'static, App> {
    let mut harness = Harness::builder().with_size(size).build_eframe(move |cc| {
        crate::install_fonts(&cc.egui_ctx, &Settings::default()).unwrap();
        App::with_store(
            &cc.egui_ctx,
            Settings::default(),
            None,
            Some(project),
            Store::in_memory(),
        )
    });
    harness.run_steps(3);
    harness
}

/// Avanza fotogramas hasta que se cumpla la condición (los shells y checks son reales).
fn wait_until(harness: &mut Harness<'_, App>, what: &str, done: impl Fn(&App) -> bool) {
    let start = Instant::now();
    let (mut frames, mut slowest) = (0u32, Duration::ZERO);
    while !done(harness.state()) {
        if start.elapsed() >= Duration::from_secs(60) {
            panic!(
                "tiempo agotado: {what}\n{}",
                timed_out(harness.state(), frames, slowest)
            );
        }
        let step = Instant::now();
        harness.run_steps(2);
        slowest = slowest.max(step.elapsed());
        frames += 1;
        std::thread::sleep(Duration::from_millis(50));
    }
    log_wait(what, start.elapsed(), frames, slowest);
}

/// Con `FORGE_E2E_LOG=<archivo>`, cada espera apunta cuánto tardó (para comparar en el CI).
fn log_wait(what: &str, took: Duration, frames: u32, slowest: Duration) {
    use std::io::Write as _;
    let Some(path) = std::env::var_os("FORGE_E2E_LOG") else {
        return;
    };
    let test = std::thread::current().name().unwrap_or("?").to_string();
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(
            f,
            "{test}\t{what}\t{:.2}\t{frames}\t{:.0}\t{}",
            took.as_secs_f32(),
            slowest.as_secs_f32() * 1000.0,
            load()
        );
    }
}

/// Lo que se imprime al agotarse una espera: la carga de la máquina, los procesos que cuelgan
/// del test y cada terminal con su estado y su pantalla.
fn timed_out(app: &App, frames: u32, slowest: Duration) -> String {
    format!(
        "--- {frames} vueltas, el fotograma más lento {:.0} ms\n--- carga: {}\n--- procesos:\n{}\n{}",
        slowest.as_secs_f32() * 1000.0,
        load(),
        processes(),
        ws(app).diagnose()
    )
}

/// Carga media (1, 5, 15 min), núcleos y hilos de test.
fn load() -> String {
    let avg = if cfg!(target_os = "macos") {
        std::process::Command::new("sysctl")
            .args(["-n", "vm.loadavg"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default()
    } else {
        std::fs::read_to_string("/proc/loadavg").unwrap_or_default()
    };
    let cpus = std::thread::available_parallelism().map_or(0, |n| n.get());
    let threads = std::env::var("RUST_TEST_THREADS").unwrap_or_else(|_| "?".into());
    format!(
        "{} · {cpus} núcleos · RUST_TEST_THREADS={threads}",
        avg.trim()
    )
}

/// Procesos descendientes de este test (shells y lo que lanzan), con su estado y tiempo de CPU.
fn processes() -> String {
    if cfg!(windows) {
        return String::new();
    }
    let Ok(out) = std::process::Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,stat=,etime=,time=,command="])
        .output()
    else {
        return String::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let rows: Vec<(u32, u32, &str)> = text
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            Some((w.next()?.parse().ok()?, w.next()?.parse().ok()?, l))
        })
        .collect();
    let mut mine = vec![std::process::id()];
    let mut i = 0;
    while i < mine.len() {
        let parent = mine[i];
        mine.extend(rows.iter().filter(|r| r.1 == parent).map(|r| r.0));
        i += 1;
    }
    rows.iter()
        .filter(|r| mine[1..].contains(&r.0))
        .map(|r| r.2.trim())
        .collect::<Vec<_>>()
        .join("\n")
}

fn ws(app: &App) -> &Workspace {
    &app.workspaces[0]
}

fn ws_mut(app: &mut App) -> &mut Workspace {
    &mut app.workspaces[0]
}

#[test]
fn split_and_close_panels_with_shortcuts() {
    let _serial = serial();
    let mut h = app(project("split"));
    assert_eq!(ws(h.state()).panel_count(), 1);

    h.key_press_modifiers(CMD, Key::D);
    h.run_steps(2);
    assert_eq!(ws(h.state()).panel_count(), 2, "⌘D divide a la derecha");

    h.key_press_modifiers(CMD_SHIFT, Key::D);
    h.run_steps(2);
    assert_eq!(ws(h.state()).panel_count(), 3, "⌘⇧D divide hacia abajo");

    h.key_press_modifiers(CMD, Key::W);
    h.run_steps(2);
    assert_eq!(
        ws(h.state()).panel_count(),
        2,
        "⌘W cierra el panel enfocado"
    );
}

/// Plan #42, fase 4: «Revisar cambios» (panel de Git y paleta) lanza Guard con la revisión
/// con IA aunque rules.toml no la pida.
#[test]
fn review_changes_runs_guard_with_the_ai_review() {
    let _serial = serial();
    let dir = project("review-changes");
    // Un proveedor que falla al momento: la prueba nunca llama (ni paga) a un modelo real.
    let fake = "[routing]\nprefer_local = false\n[routing.providers.nada]\ncommand = \"exit 1\"\n";
    let tasks = ["classification", "code_review", "architecture", "security"]
        .map(|t| format!("[routing.tasks.{t}]\nprovider = \"nada\"\nmodel = \"m\"\n"))
        .concat();
    std::fs::write(dir.join(".forge/routing.toml"), format!("{fake}{tasks}")).unwrap();
    let mut h = app(dir);
    // Los ítems llegan en segundo plano, al leer el diff.
    fn has_ai_in(a: &App) -> bool {
        ws(a)
            .guard
            .run
            .as_ref()
            .is_some_and(|r| r.snapshot(|r| r.items.iter().any(|i| i.id == "ai-review")))
    }
    palette(&mut h, "revisar cambios");
    h.run_steps(2);
    assert!(ws(h.state()).guard.open, "lo muestra en el panel de Guard");
    wait_until(&mut h, "revisión con IA", has_ai_in);
    assert_eq!(ws(h.state()).guard.stage, guard::Stage::Commit);
    // El botón del panel de Git hace lo mismo.
    if let Some(run) = &ws(h.state()).guard.run {
        run.cancel();
    }
    h.state_mut().workspaces[0].guard.run = None;
    // Guard se dibuja en el lugar del panel de Git: se cierra. project() deja cambios preparados.
    h.state_mut().workspaces[0].guard.open = false;
    h.key_press_modifiers(CMD_SHIFT, Key::G);
    h.run_steps(2);
    wait_until(&mut h, "estado de git", |a| ws(a).git.data.is_some());
    h.run_steps(2);
    h.get_by_label_contains("Revisar cambios").click();
    h.run_steps(2);
    wait_until(&mut h, "revisión con IA", has_ai_in);
    if let Some(run) = &ws(h.state()).guard.run {
        run.cancel();
    }
}

/// En una terminal de agente, soltar un archivo no escribe su ruta: queda como tarjeta (como
/// en la extensión de VS Code) y la ruta se añade al mensaje al pulsar Enter.
#[test]
fn dropped_files_become_cards_in_an_agent_terminal_and_go_with_enter() {
    #[derive(Debug)]
    struct Dropped(std::path::PathBuf);
    impl egui::DroppedFile for Dropped {
        fn path(&self) -> &std::path::Path {
            &self.0
        }
        fn bytes(&self) -> Result<Vec<u8>, String> {
            Ok(Vec::new())
        }
    }
    let _serial = serial();
    let dir = project("cards");
    // Un "agente" que es un shell: lo que llega al pulsar Enter se ve en pantalla.
    let shell = if cfg!(windows) { "powershell" } else { "sh" };
    std::fs::write(
        dir.join(".forge/agents.toml"),
        format!("[[agents]]\nid = \"fake\"\nname = \"Agente\"\ncommand = \"{shell}\"\n"),
    )
    .unwrap();
    let mut h = app(dir.clone());
    wait_until(&mut h, "shell listo", |a| {
        ws(a).is_quiet(Duration::from_millis(500))
    });
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    h.state_mut().workspaces[0].ask_agent(&ctx, "fake", "echo", area);
    wait_until(&mut h, "agente abierto", |a| ws(a).panel_count() == 2);
    wait_until(&mut h, "agente listo", |a| {
        ws(a).is_quiet(Duration::from_millis(500))
    });
    let file = dir.join("informe.pdf");
    std::fs::write(&file, b"%PDF").unwrap();
    h.input_mut()
        .dropped_files
        .push(std::sync::Arc::new(Dropped(file)));
    wait_until(&mut h, "una tarjeta", |a| {
        ws(a).focus_attachments().len() == 1
    });
    h.get_by_label_contains("informe.pdf");
    assert!(
        !ws(h.state()).focus_screen().contains("informe"),
        "sin ruta escrita"
    );
    h.key_press(Key::Enter);
    wait_until(&mut h, "la ruta va con el mensaje", |a| {
        ws(a)
            .focus_screen()
            .replace('\n', "")
            .contains("informe.pdf")
    });
    assert!(
        ws(h.state()).focus_attachments().is_empty(),
        "Enter vacía las tarjetas"
    );
}

/// Soltar un archivo sobre la ventana pega su ruta en la terminal enfocada (una imagen para
/// el agente); soltar una carpeta abre su proyecto.
#[test]
fn dropped_files_paste_their_path_and_folders_open_a_project() {
    #[derive(Debug)]
    struct Dropped(std::path::PathBuf);
    impl egui::DroppedFile for Dropped {
        fn path(&self) -> &std::path::Path {
            &self.0
        }
        fn bytes(&self) -> Result<Vec<u8>, String> {
            Ok(Vec::new())
        }
    }
    let _serial = serial();
    let dir = project("drop");
    let mut h = app(dir.clone());
    let image = dir.join("captura de pantalla.png");
    std::fs::write(&image, b"png").unwrap();
    // PowerShell descarta lo que se escribe antes de su prompt: se espera a que aparezca.
    // No basta con que haya algo en pantalla: PowerShell escribe antes de tener el prompt
    // listo. Se espera además a que el shell se calle, como con el agente.
    wait_until(&mut h, "el prompt", |a| {
        !ws(a).focus_screen().trim().is_empty() && ws(a).is_quiet(Duration::from_millis(500))
    });
    h.input_mut()
        .dropped_files
        .push(std::sync::Arc::new(Dropped(image)));
    h.run_steps(2);
    // Una ruta larga (Windows) puede partirse en dos líneas de la pantalla.
    wait_until(&mut h, "la ruta en la terminal", |a| {
        ws(a).focus_screen().replace('\n', "").contains("captura")
    });
    assert_eq!(h.state().workspaces.len(), 1, "un archivo no abre proyecto");
    let other = project("drop-folder");
    h.input_mut()
        .dropped_files
        .push(std::sync::Arc::new(Dropped(other)));
    h.run_steps(3);
    assert_eq!(
        h.state().workspaces.len(),
        2,
        "una carpeta abre su proyecto"
    );
}

/// Sin barra de menús nativa (Windows, Linux) el nombre de la app va en la barra superior,
/// junto a los botones de la ventana; en macOS ya lo pone su barra de menús.
#[test]
fn the_app_name_shows_in_the_toolbar_without_a_native_menu_bar() {
    let _serial = serial();
    let mut h = app(project("app-name"));
    h.state_mut().menu_button = false;
    h.run_steps(2);
    assert!(
        h.query_by_label("Forge").is_none(),
        "macOS: lo pone su barra de menús"
    );
    h.state_mut().menu_button = true;
    h.run_steps(2);
    h.get_by_label("Forge");
}

#[test]
fn guard_validates_the_commit_from_the_panel() {
    let _serial = serial();
    let mut h = app(project("guard"));
    h.key_press_modifiers(CMD, Key::G);
    h.run_steps(2);
    assert!(ws(h.state()).guard.open, "⌘G abre Guard");

    h.get_by_label_contains("Ejecutar").click();
    h.run_steps(2);
    wait_until(&mut h, "Guard termina", |a| {
        ws(a)
            .guard
            .run
            .as_ref()
            .is_some_and(|r| r.snapshot(|r| r.finished()))
    });
    h.run_steps(2);
    let verdict = ws(h.state())
        .guard
        .run
        .as_ref()
        .unwrap()
        .snapshot(|r| r.verdict());
    assert_eq!(verdict, guard::Verdict::Ready);
    h.get_by_label_contains("Listo para commit");
    h.get_by_label_contains("Crear commit");
}

#[test]
fn memory_note_created_from_the_panel_is_searchable() {
    let _serial = serial();
    let dir = project("memory");
    let mut h = app(dir.clone());
    h.key_press_modifiers(CMD_SHIFT, Key::M);
    h.run_steps(2);
    assert!(ws(h.state()).memory.open, "⌘⇧M abre la memoria");

    h.get_by_label_contains("Nueva nota").click();
    h.run_steps(2);
    // Campo de texto por su texto de ayuda (placeholder).
    let title = h.get_by(|n| n.placeholder() == Some("Título"));
    title.focus();
    title.type_text("Vacunación por lotes");
    let tags = h.get_by(|n| n.placeholder() == Some("Etiquetas, separadas por comas"));
    tags.focus();
    tags.type_text("vacunas");
    h.run_steps(2);
    h.get_by_label("Guardar").click();
    h.run_steps(3);

    let found = h
        .state()
        .store
        .as_ref()
        .unwrap()
        .search_memories(&dir, "vacunacion", None, 10)
        .unwrap();
    assert_eq!(found.len(), 1, "la búsqueda ignora tildes");
    assert_eq!(found[0].title, "Vacunación por lotes");
    h.get_by_label_contains("Vacunación por lotes");

    // Las etiquetas están en un desplegable (con muchas, los botones llenaban el panel).
    assert!(
        h.query_by_label_contains("#vacunas").is_none(),
        "cerrado, no se ven"
    );
    // Un desplegable de egui lleva lo elegido como valor, no como etiqueta.
    h.get_by(|n| n.value().is_some_and(|v| v.contains("Etiquetas")))
        .click();
    h.run_steps(2);
    h.get_by_label_contains("#vacunas").click();
    h.run_steps(3);
    assert_eq!(
        ws(h.state()).memory.results.len(),
        1,
        "el filtro de etiqueta se combina con la búsqueda"
    );
}

#[test]
fn memory_can_be_archived_and_restored_from_the_panel() {
    let _serial = serial();
    let dir = project("memory-archive");
    let mut h = app(dir.clone());
    let id = h
        .state()
        .store
        .as_ref()
        .unwrap()
        .add_memory(&dir, "decision", "Sonidos con afplay", "x", "", "x")
        .unwrap();
    let status = |h: &Harness<'_, App>| {
        h.state()
            .store
            .as_ref()
            .unwrap()
            .get_memory(&dir, id)
            .unwrap()
            .unwrap()
            .status
    };
    h.key_press_modifiers(CMD_SHIFT, Key::M);
    h.run_steps(3);
    h.get_by_label_contains("Sonidos con afplay").click();
    h.run_steps(2);
    h.get_by_label("Archivar").click();
    h.run_steps(3);
    assert_eq!(status(&h), "archived");
    // Se sigue viendo, marcada, y se puede restaurar.
    h.get_by_label_contains("archivada");
    h.get_by_label("Restaurar").click();
    h.run_steps(3);
    assert_eq!(status(&h), "active");
    // «Se ignoró»: el dueño anota que un agente no la tuvo en cuenta.
    h.get_by_label("Se ignoró").click();
    h.run_steps(3);
    let stats = h.state().store.as_ref().unwrap().memory_stats().unwrap();
    assert_eq!(stats[&id].forgotten, 1);
    h.get_by_label_contains("ignorada 1");
}

#[test]
fn guard_blocks_a_commit_with_a_secret() {
    let _serial = serial();
    let dir = project("secret");
    std::fs::write(
        dir.join("config.ts"),
        "export const key = \"AKIAIOSFODNN7EXAMPLE\";\n",
    )
    .unwrap();
    std::process::Command::new("git")
        .args(["add", "-A"])
        .current_dir(&dir)
        .status()
        .unwrap();
    let mut h = app(dir);
    h.key_press_modifiers(CMD, Key::G);
    h.run_steps(2);
    h.get_by_label_contains("Ejecutar").click();
    wait_until(&mut h, "Guard termina", |a| {
        ws(a)
            .guard
            .run
            .as_ref()
            .is_some_and(|r| r.snapshot(|r| r.finished()))
    });
    h.run_steps(2);
    let verdict = ws(h.state())
        .guard
        .run
        .as_ref()
        .unwrap()
        .snapshot(|r| r.verdict());
    assert_eq!(verdict, guard::Verdict::Blocked);
    // Se ofrece omitir con motivo y no se ofrece crear el commit.
    h.get_by_label_contains("Omitir con motivo");
    assert!(h.query_by_label_contains("Crear commit").is_none());
}

/// Un push que bloqueó el hook de git (desde la terminal) aparece en la pestaña Push del
/// panel, y su regla se omite con motivo desde ahí, atada a ese mismo push.
#[test]
fn a_push_blocked_in_the_terminal_can_be_approved_from_the_panel() {
    let _serial = serial();
    let dir = project("approve-push");
    let mut h = app(dir.clone());
    let report = forge_core::evidence::Report {
        project: dir.to_string_lossy().into_owned(),
        stage: guard::Stage::Push,
        candidate: Some(forge_core::candidate::Candidate {
            id: "approve-push-ead9a7".into(),
            tree: "t".into(),
            head: "c6ad7c6".into(),
            diff_hash: "hash-del-push".into(),
            isolated: false,
        }),
        branch: "staging".into(),
        started_at: store::now(),
        finished_at: store::now(),
        verdict: guard::Verdict::Blocked,
        progress: (4, 4),
        items: vec![forge_core::evidence::ReportItem {
            id: "lines".into(),
            label: "7.379 líneas modificadas (límite 4.000)".into(),
            level: guard::Level::Block,
            details: vec![],
        }],
        checks: vec![],
        error: None,
    };
    let store = h.state().store.as_ref().unwrap();
    store.save_validation(&dir, &report).unwrap();
    h.key_press_modifiers(CMD, Key::G);
    h.run_steps(2);
    h.get_by_label("Push").click();
    h.run_steps(3);
    h.get_by_label_contains("7.379 líneas");
    h.get_by_label_contains("Omitir con motivo").click();
    h.run_steps(2);
    h.get_by(|n| n.placeholder().is_some_and(|p| p.starts_with("Motivo")))
        .click();
    h.run_steps(2);
    h.get_by(|n| n.placeholder().is_some_and(|p| p.starts_with("Motivo")))
        .type_text("Snapshot de drizzle");
    h.run_steps(2);
    let form = |h: &Harness<'_, App>| {
        ws(h.state())
            .guard
            .allow
            .as_ref()
            .map(|f| (f.reason.clone(), f.target.clone()))
    };
    assert!(
        form(&h).is_some_and(|(r, t)| r == "Snapshot de drizzle" && t.is_some()),
        "{:?}",
        form(&h)
    );
    h.get_by_label("Registrar excepción").click();
    h.run_steps(3);
    assert!(form(&h).is_none(), "el formulario se cierra");
    let store = h.state().store.as_ref().unwrap();
    let exceptions = store.exceptions(&dir).unwrap();
    assert_eq!(exceptions.len(), 1);
    let e = &exceptions[0];
    assert_eq!(
        (
            e.rule.as_str(),
            e.stage,
            e.candidate.as_str(),
            e.branch.as_str()
        ),
        ("lines", guard::Stage::Push, "hash-del-push", "staging")
    );
}

/// Abre la paleta con ⌘K, escribe la consulta y elige el primer resultado con Enter.
fn palette(h: &mut Harness<'_, App>, query: &str) {
    h.key_press_modifiers(CMD, Key::K);
    h.run_steps(2);
    assert!(h.state().palette.is_some(), "⌘K abre la paleta");
    h.get_by(|n| {
        n.placeholder()
            .is_some_and(|p| p.starts_with("Buscar acciones"))
    })
    .type_text(query);
    h.run_steps(2);
    h.key_press(Key::Enter);
    h.run_steps(3);
    assert!(
        h.state().palette.is_none(),
        "Enter ejecuta y cierra la paleta"
    );
}

#[test]
fn command_palette_runs_actions_by_fuzzy_name() {
    let _serial = serial();
    let mut h = app(project("palette"));
    // "divder" → "Dividir a la derecha".
    palette(&mut h, "divder");
    assert_eq!(ws(h.state()).panel_count(), 2);

    palette(&mut h, "nueva nota");
    let ws = ws(h.state());
    assert!(
        ws.memory.open && ws.memory.form.is_some(),
        "abre la memoria con el formulario"
    );

    // Escape cierra sin ejecutar nada.
    h.key_press_modifiers(CMD, Key::K);
    h.run_steps(2);
    h.key_press(Key::Escape);
    h.run_steps(2);
    assert!(h.state().palette.is_none());
}

#[test]
fn the_palette_opens_a_project_file_by_name() {
    let _serial = serial();
    let mut h = app(project("palette-files"));
    assert!(!ws(h.state()).files.open);
    palette(&mut h, "main.ts");
    let ws = ws(h.state());
    assert!(ws.files.open, "abre el panel de archivos");
    assert_eq!(
        ws.files.viewer.as_ref().map(|v| v.path.as_str()),
        Some("main.ts")
    );
}

#[test]
fn pull_request_draft_after_guard_passes() {
    let _serial = serial();
    let dir = project("pr");
    // Rama con un commit nuevo frente a main (repositorio local, sin remoto: nada se publica).
    let ok = std::process::Command::new("sh")
        .args([
            "-c",
            "git commit -qm inicio && git switch -qc feat/vacunas \
             && echo 'export const y = 2;' > y.ts && git add -A && git commit -qm 'Registrar vacunas por lote'",
        ])
        .current_dir(&dir)
        .status()
        .unwrap()
        .success();
    assert!(ok);
    let mut h = app(dir.clone());
    palette(&mut h, "validar pull request");
    wait_until(&mut h, "Guard termina", |a| {
        ws(a)
            .guard
            .run
            .as_ref()
            .is_some_and(|r| r.snapshot(|r| r.finished()))
    });
    h.run_steps(2);
    assert_eq!(ws(h.state()).guard.stage, Stage::PullRequest);

    h.get_by_label_contains("Crear PR").click();
    h.run_steps(3);
    let pr = ws(h.state()).guard.pr.clone().expect("formulario del PR");
    assert_eq!(pr.base, "main");
    assert_eq!(pr.title, "Registrar vacunas por lote");
    assert!(pr.body.contains("## Validación"));

    let panels = ws(h.state()).panel_count();
    h.get_by_label("Crear en GitHub").click();
    h.run_steps(3);
    assert!(ws(h.state()).guard.pr.is_none());
    assert_eq!(
        ws(h.state()).panel_count(),
        panels + 1,
        "gh corre en un panel nuevo"
    );
    assert!(dir.join(".git/FORGE_PR_BODY.md").exists());
}

#[test]
fn dangerous_command_dialog_answers_the_terminal() {
    let _serial = serial();
    let dir = project("approval");
    let approvals = dir.join(".approvals");
    std::fs::create_dir_all(&approvals).unwrap();
    let mut h = app(dir.clone());
    let ctx = h.ctx.clone();
    h.state_mut().watch_approvals(&ctx, approvals.clone());
    // Lo que deja un `git push --force` lanzado por un agente desde una terminal de Forge.
    let request = forge_core::danger::Request {
        id: "1-1".into(),
        command: "git push --force".into(),
        reason: "reescribe la historia del remoto (git push --force)".into(),
        cwd: dir.clone(),
        project: Some(dir.clone()),
        origin: Some("Claude Code".into()),
        pid: std::process::id(),
    };
    std::fs::write(
        approvals.join("1-1.json"),
        serde_json::to_vec(&request).unwrap(),
    )
    .unwrap();
    wait_until(&mut h, "llega la solicitud", |a| {
        a.approvals.lock().is_ok_and(|p| !p.is_empty())
    });
    h.run_steps(3);
    h.get_by_label_contains("Claude Code quiere ejecutar");
    h.get_by_label("git push --force");
    h.get_by_label("Denegar").click();
    h.run_steps(3);
    assert!(
        approvals.join("1-1.deny").exists(),
        "la terminal recibe el rechazo"
    );
    assert!(
        h.query_by_label("Denegar").is_none(),
        "el diálogo se cierra"
    );
}

#[test]
fn plans_backlog_phases_and_tasks_from_the_panel() {
    let _serial = serial();
    let dir = project("ideas");
    let mut h = app(dir.clone());
    h.key_press_modifiers(CMD_SHIFT, Key::I);
    h.run_steps(2);
    assert!(ws(h.state()).ideas.open, "⌘⇧I abre Planes");

    // Una idea al backlog desde el campo rápido.
    let input = h.get_by(|n| n.placeholder().is_some_and(|p| p.starts_with("Nueva idea")));
    input.focus();
    input.type_text("Exportar vacunas a Excel");
    h.run_steps(1);
    h.key_press(Key::Enter);
    h.run_steps(3);
    let store = |h: &Harness<'_, App>, p: Option<&Path>| {
        h.state()
            .store
            .as_ref()
            .unwrap()
            .list_ideas(p, true)
            .unwrap()
    };
    let ideas = store(&h, Some(&dir));
    assert_eq!(ideas[0].title, "Exportar vacunas a Excel");
    assert_eq!(ideas[0].source, "usuario");

    // Un agente crea un plan por MCP: aparece solo, con su avance.
    let mut model = forge_core::ideas::Phase::new("Modelo");
    model.branch = Some("feat/lotes".into());
    model.tasks = vec![forge_core::ideas::Task {
        text: "Tabla lotes".into(),
        done: false,
    }];
    let plan = h
        .state()
        .store
        .as_ref()
        .unwrap()
        .add_plan(
            Some(&dir),
            "Vacunas por lote",
            "",
            &[model, forge_core::ideas::Phase::new("Pantalla")],
            "claude-code",
        )
        .unwrap();
    wait_until(&mut h, "el plan del agente aparece", |a| {
        ws(a).ideas.items.len() == 2
    });
    h.run_steps(2);
    h.get_by_label_contains("Fase 1 de 2 · Modelo");
    let get = |h: &Harness<'_, App>| {
        store(h, Some(&dir))
            .into_iter()
            .find(|i| i.id == plan)
            .unwrap()
    };

    // Un plan que crea un agente se abre desplegado y resaltado: se empieza la fase 1 y
    // se tacha la tarea.
    assert_eq!(ws(h.state()).ideas.highlighted, Some(plan));
    h.get_by_label_contains("pasar a En progreso — Modelo")
        .click();
    h.run_steps(3);
    assert_eq!(
        get(&h).status,
        "doing",
        "empezar una fase pone el plan en progreso"
    );
    h.get_by_label("Tachar: Tabla lotes").click();
    h.run_steps(3);
    assert!(get(&h).phases[0].tasks[0].done);
    h.get_by_label_contains("feat/lotes"); // chip de la rama

    // Añadir una fase a mano.
    h.get_by_label_contains("Añadir fase").click();
    h.run_steps(2);
    let field = h.get_by(|n| n.placeholder().is_some_and(|p| p.starts_with("Nueva fase")));
    field.type_text("Tests");
    h.run_steps(1);
    h.key_press(Key::Enter);
    h.run_steps(3);
    assert_eq!(get(&h).phases.len(), 3);

    // Completar la idea del backlog: pasa a la sección Completado.
    h.get_by_label("Marcar como completada: Exportar vacunas a Excel")
        .click();
    h.run_steps(3);
    assert!(
        store(&h, Some(&dir))
            .iter()
            .any(|i| i.title == "Exportar vacunas a Excel" && i.done())
    );
    h.get_by_label_contains("COMPLETADO");

    // Lista general en Inicio.
    h.key_press_modifiers(CMD_SHIFT, Key::H);
    h.run_steps(3);
    let input = h.get_by(|n| n.placeholder().is_some_and(|p| p.starts_with("Nueva idea")));
    input.focus();
    input.type_text("App para talleres");
    h.run_steps(1);
    h.key_press(Key::Enter);
    h.run_steps(3);
    assert_eq!(store(&h, None)[0].title, "App para talleres");
}

#[test]
fn mcp_plan_opens_and_highlights_plans() {
    let _serial = serial();
    let dir = project("mcp-plan");
    let mut h = app(dir.clone());
    let plan = h
        .state()
        .store
        .as_ref()
        .unwrap()
        .add_plan(
            Some(&dir),
            "Exportación fiable",
            "",
            &[forge_core::ideas::Phase::new("Modelo")],
            "claude-code",
        )
        .unwrap();
    h.state_mut().workspaces[0].ideas.dirty = true;
    h.run_steps(3);
    let ideas = &ws(h.state()).ideas;
    assert!(ideas.open, "un plan del MCP abre Planes");
    assert_eq!(ideas.highlighted, Some(plan));
    assert_eq!(ideas.toggled.get(&plan), Some(&true));
}

fn app_with(store: Store, open: Option<PathBuf>) -> Harness<'static, App> {
    let mut harness = Harness::builder()
        .with_size([1280.0, 800.0])
        .build_eframe(move |cc| {
            crate::install_fonts(&cc.egui_ctx, &Settings::default()).unwrap();
            App::with_store(&cc.egui_ctx, Settings::default(), None, open, Ok(store))
        });
    harness.run_steps(3);
    harness
}

#[test]
fn only_the_active_project_starts_and_the_rest_sleep() {
    let _serial = serial();
    let (a, b) = (project("sleep-a"), project("sleep-b"));
    // Dos proyectos abiertos al cerrar Forge la última vez; el activo era A.
    let store = Store::in_memory().unwrap();
    for p in [&a, &b] {
        store
            .touch(p, p.file_name().unwrap().to_str().unwrap())
            .unwrap();
    }
    store.set_setting("active", &a.to_string_lossy()).unwrap();
    let mut h = app_with(store, None);
    h.run_steps(3);
    let state = h.state();
    assert_eq!(state.workspaces.len(), 2);
    assert!(!state.workspaces[0].is_dormant() && state.workspaces[0].panel_count() == 1);
    assert!(
        state.workspaces[1].is_dormant(),
        "B no arranca hasta entrar"
    );
    assert_eq!(state.workspaces[1].panel_count(), 0);

    // ⌘2 entra en B y lo despierta.
    h.key_press_modifiers(CMD, Key::Num2);
    h.run_steps(3);
    assert_eq!(h.state().active, Some(1));
    assert!(!h.state().workspaces[1].is_dormant());
    assert_eq!(h.state().workspaces[1].panel_count(), 1);

    // ⌃⌥Tab vuelve al anterior (⌃Tab es de las terminales del panel).
    h.key_press_modifiers(Modifiers::CTRL | Modifiers::ALT, Key::Tab);
    h.run_steps(3);
    assert_eq!(h.state().active, Some(0));
    // Repetido (soltando Ctrl entre medias) alterna siempre, sin pulsaciones perdidas.
    for expected in [1, 0, 1, 0] {
        h.key_press_modifiers(Modifiers::CTRL | Modifiers::ALT, Key::Tab);
        h.run_steps(2);
        assert_eq!(h.state().active, Some(expected));
    }

    // Dormir A desde la paleta: cierra sus terminales y conserva el layout.
    palette(&mut h, "dormir proyecto");
    assert!(h.state().workspaces[0].is_dormant());
    assert_eq!(h.state().active, None);
    assert!(h.state().workspaces[0].saved_state().is_some());
}

#[test]
fn background_process_failure_lights_the_project() {
    let _serial = serial();
    let dir = project("attention");
    std::fs::write(
        dir.join(".forge/project.toml"),
        "[[processes]]\nid = \"api\"\nname = \"API\"\ncommand = \"while [ ! -f fail-now ]; do sleep 0.1; done; exit 3\"\nrestart = \"on-workspace-open\"\n",
    )
    .unwrap();
    let mut h = app(dir.clone());
    assert_eq!(ws(h.state()).attention(), None);
    h.key_press_modifiers(CMD_SHIFT, Key::H); // se sale del proyecto antes de que falle
    h.run_steps(2);
    // Falla solo cuando ya no se está viendo (sin depender de lo que tarde el shell).
    std::fs::write(dir.join("fail-now"), "").unwrap();
    wait_until(&mut h, "aviso del proceso fallido", |a| {
        ws(a).attention().is_some()
    });
    assert_eq!(
        ws(h.state()).attention(),
        Some(crate::workspace::Attention::Failed("API".into()))
    );
    // Al entrar se apaga.
    h.key_press_modifiers(CMD, Key::Num1);
    h.run_steps(3);
    assert_eq!(ws(h.state()).attention(), None);
}

/// Plan #237 fase 2: un hallazgo bloqueante del revisor enciende el aviso «Guard bloqueó» (con
/// su norma) en cuanto llega, mientras otro revisor sigue revisando.
#[test]
fn a_blocking_reviewer_finding_alerts_before_the_review_ends() {
    let _serial = serial();
    let dir = project("instant-alert");
    std::fs::write(
        dir.join(".forge/rules.toml"),
        "[commit]\nrequire_ai_review = true\n",
    )
    .unwrap();
    std::fs::write(
        dir.join(".forge/norms.toml"),
        "[[norms]]\nid = \"sql-params\"\nseverity = \"blocking\"\npaths = [\"src/api/**\"]\nlook_for = \"SQL built by concatenation\"\n",
    )
    .unwrap();
    // Un revisor propio lento: no responde hasta que exista `release`.
    std::fs::write(
        dir.join(".forge/agents.toml"),
        "[[reviewers]]\nid = \"slowpoke\"\npaths = [\"lib/**\"]\nfocus = \"slowpoke area\"\n",
    )
    .unwrap();
    let release = dir.join("release");
    // Si el test falla antes de tiempo, el proveedor lento no queda esperando.
    struct Release(std::path::PathBuf);
    impl Drop for Release {
        fn drop(&mut self) {
            let _ = std::fs::write(&self.0, "");
        }
    }
    let _release = Release(release.clone());
    // Proveedor falso (nunca un modelo real): bloquea si recibe la norma y el lento espera.
    let block = r#"{"verdict":"block","confidence":0.9,"summary":"concatenated SQL","findings":[{"severity":"blocking","file":"src/api/users.ts","line":1,"norm":"sql-params","message":"query built by concatenation"}]}"#;
    let approve = r#"{"verdict":"approve","confidence":0.9,"summary":"ok","findings":[]}"#;
    let command = if cfg!(windows) {
        format!(
            "$p = [IO.StreamReader]::new([Console]::OpenStandardInput()).ReadToEnd(); if ($p.Contains('sql-params')) {{ echo '{block}' }} else {{ if ($p.Contains('slowpoke')) {{ while (-not (Test-Path -LiteralPath '{}')) {{ Start-Sleep -Milliseconds 100 }} }}; echo '{approve}' }}",
            release.display()
        )
    } else {
        format!(
            "p=$(cat); case \"$p\" in *sql-params*) echo '{block}';; *slowpoke*) while [ ! -f '{}' ]; do sleep 0.1; done; echo '{approve}';; *) echo '{approve}';; esac",
            release.display()
        )
    };
    let tasks = ["classification", "code_review", "architecture", "security"]
        .map(|t| format!("[routing.tasks.{t}]\nprovider = \"fake\"\nmodel = \"m\"\n"))
        .concat();
    std::fs::write(
        dir.join(".forge/routing.toml"),
        format!(
            "[routing]\nprefer_local = false\n[routing.providers.fake]\nlocal = true\ncommand = '''{command}'''\n{tasks}"
        ),
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("src/api")).unwrap();
    std::fs::create_dir_all(dir.join("lib")).unwrap();
    std::fs::write(
        dir.join("src/api/users.ts"),
        "export const q = (id: string) => \"SELECT * FROM users WHERE id = \" + id;\n",
    )
    .unwrap();
    std::fs::write(dir.join("lib/util.ts"), "export const one = 1;\n").unwrap();
    std::process::Command::new("git")
        .args(["add", "-A"])
        .current_dir(&dir)
        .status()
        .unwrap();
    let mut h = app(dir);
    h.key_press_modifiers(CMD, Key::G);
    h.run_steps(2);
    h.get_by_label_contains("Ejecutar").click();
    h.run_steps(2);
    // Se sale del proyecto: el aviso es para cuando no se está mirando.
    h.key_press_modifiers(CMD_SHIFT, Key::H);
    h.run_steps(2);
    wait_until(&mut h, "aviso del hallazgo bloqueante", |a| {
        ws(a).attention() == Some(crate::workspace::Attention::Blocked)
    });
    let (slow, what) = ws(h.state()).guard.run.as_ref().unwrap().snapshot(|r| {
        let slow = r.items.iter().find(|i| i.id == "reviewer:slowpoke");
        (
            slow.map(|i| i.level),
            r.first_blocking().unwrap_or_default(),
        )
    });
    assert_eq!(
        slow,
        Some(guard::Level::Pending),
        "el aviso llega antes de que termine la revisión"
    );
    assert!(
        what.contains("[blocking]") && what.contains("sql-params"),
        "la notificación dice gravedad y norma: {what}"
    );
    std::fs::write(&release, "").unwrap();
    wait_until(&mut h, "Guard termina", |a| {
        ws(a)
            .guard
            .run
            .as_ref()
            .is_some_and(|r| r.snapshot(|r| r.finished()))
    });
    // Un solo aviso por ejecución, y al entrar se apaga.
    h.key_press_modifiers(CMD, Key::Num1);
    h.run_steps(3);
    assert_eq!(ws(h.state()).attention(), None);
}

#[test]
#[cfg_attr(
    windows,
    ignore = "its agent uses `seq`, which PowerShell doesn't have"
)]
fn agent_that_finishes_in_the_background_lights_the_project() {
    let _serial = serial();
    let dir = project("agent");
    // Agente de prueba: trabaja un momento (escribe) y se queda esperando.
    std::fs::write(
        dir.join(".forge/agents.toml"),
        "[[agents]]\nid = \"fake\"\nname = \"Agente de prueba\"\ncommand = \"sleep 1; seq 1 2000; sleep 60\"\n",
    )
    .unwrap();
    let mut h = app(dir);
    let ctx = h.ctx.clone();
    h.state_mut().apply(
        &ctx,
        UiCmd::OpenAgent("fake".into(), false),
        Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0)),
    );
    h.run_steps(2);
    h.key_press_modifiers(CMD_SHIFT, Key::H);
    h.run_steps(2);
    wait_until(&mut h, "aviso del agente", |a| ws(a).attention().is_some());
    assert_eq!(
        ws(h.state()).attention(),
        Some(crate::workspace::Attention::Agent(
            "Agente de prueba".into()
        ))
    );
}

#[test]
fn cmd_f_opens_terminal_search_and_esc_closes_it() {
    let _serial = serial();
    let mut h = app(project("find"));
    let search = |h: &Harness<'_, App>| {
        h.query_by(|n| n.placeholder() == Some("Buscar en la terminal"))
            .is_some()
    };
    assert!(!search(&h));
    h.key_press_modifiers(CMD, Key::F);
    h.run_steps(3);
    assert!(search(&h), "⌘F abre la búsqueda");
    h.key_press(Key::Escape);
    h.run_steps(3);
    assert!(!search(&h), "Esc la cierra");
}

#[test]
fn search_by_meaning_can_be_removed_from_settings() {
    let _serial = serial();
    let mut h = app(project("semantic"));
    // Un modelo «instalado» en una carpeta temporal (la descarga real no se prueba aquí).
    let dir = std::env::temp_dir().join(format!("forge-e2e-model-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for (name, _, _) in forge_core::embed::FILES {
        std::fs::write(dir.join(name), "x").unwrap();
    }
    h.state_mut().semantic.dir = Some(dir.clone());
    h.key_press_modifiers(CMD, Key::Comma);
    h.run_steps(3);
    h.get_by_label("Búsqueda por significado");
    h.get_by_label("Quitar el modelo").click();
    h.run_steps(3);
    assert!(!dir.exists(), "quitarlo borra el modelo");
    h.get_by_label_contains("Activar (descarga");
}

#[test]
fn cmd_comma_opens_settings() {
    let _serial = serial();
    let mut h = app(project("settings"));
    h.key_press_modifiers(CMD, Key::Comma);
    h.run_steps(3);
    assert!(h.state().settings_open, "⌘, abre Ajustes");
    h.get_by_label("Tamaño de letra");
    h.key_press(Key::Escape);
    h.run_steps(3);
    assert!(!h.state().settings_open, "Esc la cierra");
}

/// Sin barra de menús nativa (Linux, Windows): el botón ☰ junto a la barra lateral abre los
/// mismos menús que la barra de menús de macOS.
#[test]
fn the_menu_button_opens_the_app_menus() {
    let _serial = serial();
    let mut h = app(project("menu"));
    // Fuera de macOS ya viene encendido; aquí se enciende para probarlo en cualquier sistema.
    h.state_mut().menu_button = true;
    h.run_steps(2);
    let open = h.state().sidebar;
    h.get_by_label("Menú").click();
    h.run_steps(3);
    // Los submenús llevan la flecha ⏵ en su nombre.
    h.get_by_label_contains("Ver").click();
    h.run_steps(3);
    h.get_by_label_contains("Barra lateral").click();
    h.run_steps(3);
    assert_ne!(
        h.state().sidebar,
        open,
        "Ver → Barra lateral la muestra u oculta"
    );
}

#[test]
fn clickable_controls_show_the_pointing_hand() {
    let _serial = serial();
    let mut h = app(project("cursor"));
    h.key_press_modifiers(CMD, Key::Comma);
    h.run_steps(3);
    for label in ["Buscar actualizaciones", "Español"] {
        h.get_by_label_contains(label).hover();
        h.run_steps(2);
        assert_eq!(
            h.output().platform_output.cursor_icon,
            egui::CursorIcon::PointingHand,
            "{label}"
        );
    }
}

/// Ajustes por pestañas: cada opción con su ⓘ, y la pestaña elegida muestra lo suyo.
#[test]
fn settings_tabs_show_their_options_with_help() {
    let _serial = serial();
    let mut h = app(project("settings-tabs"));
    h.key_press_modifiers(CMD, Key::Comma);
    h.run_steps(3);
    assert!(
        h.query_by_label_contains("Idioma de Forge").is_some(),
        "ⓘ del idioma"
    );
    assert!(
        h.query_by_label_contains("Qué se exige en cada paso")
            .is_none()
    );
    h.get_by_label_contains("Este proyecto").click();
    h.run_steps(3);
    assert!(
        h.query_by_label_contains("Qué se exige en cada paso")
            .is_some(),
        "formulario de Guard"
    );
    assert!(h.query_by_label_contains("Idioma").is_none());
}

/// Ajustes → Este proyecto → Revisión con IA: profundidad, lentes y refutador (plan #42).
#[test]
fn review_depth_lenses_and_refuter_are_set_from_settings() {
    let _serial = serial();
    let mut h = app(project("settings-review"));
    h.key_press_modifiers(CMD, Key::Comma);
    h.run_steps(3);
    h.get_by_label_contains("Este proyecto").click();
    h.run_steps(3);
    let form = |h: &Harness<'_, App>| h.state().routing_form.as_ref().unwrap().form.clone();
    assert_eq!(
        form(&h).review_depth,
        forge_core::reviewers::DepthMode::Risk
    );
    for label in [
        "Siempre completa",
        "Legibilidad",
        "Refutar antes de bloquear",
    ] {
        // Está abajo en la pestaña: primero se desplaza hasta él.
        h.get_by_label(label).scroll_to_me();
        h.run_steps(10);
        h.get_by_label(label).click();
        h.run_steps(2);
    }
    let f = form(&h);
    assert_eq!(f.review_depth, forge_core::reviewers::DepthMode::Full);
    assert_eq!(
        f.lenses,
        ["reliability", "resilience"],
        "legibilidad quitada"
    );
    assert!(!f.refuter);
}

/// Plan #49: «Juicio» (paleta y panel de Git) lanza Guard con los dos jueces.
#[test]
fn judgment_runs_guard_with_two_judges() {
    let _serial = serial();
    let dir = project("judgment");
    // Un proveedor que falla al momento: la prueba nunca llama (ni paga) a un modelo real.
    let fake = "[routing]\nprefer_local = false\n[routing.providers.nada]\ncommand = \"exit 1\"\n";
    let tasks = ["classification", "code_review", "architecture", "security"]
        .map(|t| format!("[routing.tasks.{t}]\nprovider = \"nada\"\nmodel = \"m\"\n"))
        .concat();
    std::fs::write(dir.join(".forge/routing.toml"), format!("{fake}{tasks}")).unwrap();
    let mut h = app(dir);
    fn judged(a: &App) -> bool {
        ws(a).guard.run.as_ref().is_some_and(|r| {
            r.snapshot(|r| {
                r.items
                    .iter()
                    .any(|i| i.id == "ai-review" && i.label.starts_with("Juicio:"))
            })
        })
    }
    palette(&mut h, "juicio");
    h.run_steps(2);
    assert!(ws(h.state()).guard.open, "lo muestra en el panel de Guard");
    wait_until(&mut h, "juicio", judged);
    // El botón del panel de Git hace lo mismo.
    h.state_mut().workspaces[0].guard.run = None;
    h.state_mut().workspaces[0].guard.open = false;
    h.key_press_modifiers(CMD_SHIFT, Key::G);
    h.run_steps(2);
    wait_until(&mut h, "estado de git", |a| ws(a).git.data.is_some());
    h.run_steps(2);
    h.get_by_label_contains("Juicio").click();
    h.run_steps(2);
    wait_until(&mut h, "juicio", judged);
}

/// Ajustes → Revisión con IA: «Juicio (2 jueces)» y el modelo de los jueces (Sonnet de serie).
#[test]
fn judgment_and_its_model_are_set_from_settings() {
    let _serial = serial();
    let mut h = app(project("settings-judgment"));
    h.key_press_modifiers(CMD, Key::Comma);
    h.run_steps(3);
    h.get_by_label_contains("Este proyecto").click();
    h.run_steps(3);
    let form = |h: &Harness<'_, App>| h.state().routing_form.as_ref().unwrap().form.clone();
    assert_eq!(form(&h).judge_model, "sonnet");
    for label in ["Juicio (2 jueces)", "Opus"] {
        h.get_by_label(label).scroll_to_me();
        h.run_steps(10);
        h.get_by_label(label).click();
        h.run_steps(2);
    }
    let f = form(&h);
    assert_eq!(f.review_depth, forge_core::reviewers::DepthMode::Judgment);
    assert_eq!(f.judge_model, "opus");
}

/// Forge Jev se enciende en Ajustes → Agentes, apagado de serie, y llega a los agentes que
/// se abran después (FORGE_JEV_CHORES / --jev-chores).
#[test]
fn forge_jev_is_off_by_default_and_turns_on_from_settings() {
    let _serial = serial();
    let dir = project("forge-jev");
    let mut h = app(dir.clone());
    assert!(!h.state().modes(&dir).jev_chores);
    h.key_press_modifiers(CMD, Key::Comma);
    h.run_steps(3);
    h.get_by_label_contains("Agentes").click();
    h.run_steps(3);
    assert!(
        h.query_by_label_contains("Tareas de git a un subagente barato")
            .is_none(),
        "la parte se ve solo con Forge Jev encendido"
    );
    h.get_by_label("Elegir el modelo más barato que sirva")
        .click();
    h.run_steps(3);
    assert!(h.state().modes(&dir).jev_chores);
    // Apagar una parte la quita aunque Forge Jev siga encendido.
    h.get_by_label_contains("Tareas de git a un subagente barato")
        .click();
    h.run_steps(3);
    assert!(!h.state().modes(&dir).jev_chores);
}

/// El asesor se enciende en Ajustes → Agentes, apagado de serie, y escribe `advisorModel` en
/// los ajustes de Claude (aquí una carpeta aparte, no la del dueño).
#[test]
fn the_advisor_is_off_by_default_and_turns_on_from_settings() {
    let _serial = serial();
    let dir = project("forge-advisor");
    let config = dir.join("claude-config");
    std::fs::create_dir_all(&config).unwrap();
    // SAFETY: las pruebas e2e van de una en una (`serial`), nadie más toca el entorno.
    unsafe { std::env::set_var("CLAUDE_CONFIG_DIR", &config) };
    let mut h = app(dir.clone());
    h.key_press_modifiers(CMD, Key::Comma);
    h.run_steps(3);
    h.get_by_label_contains("Agentes").click();
    h.run_steps(3);
    let advisor_on = |h: &Harness<'_, App>| h.state().store.as_ref().unwrap().advisor();
    assert!(!advisor_on(&h));
    h.get_by_label("Sonnet con Opus de asesor").click();
    h.run_steps(3);
    assert!(advisor_on(&h));
    let text = std::fs::read_to_string(config.join("settings.json")).unwrap();
    assert!(text.contains("\"advisorModel\": \"opus\""), "{text}");
    h.get_by_label("Sonnet con Opus de asesor").click();
    h.run_steps(3);
    assert!(!advisor_on(&h));
    let text = std::fs::read_to_string(config.join("settings.json")).unwrap();
    assert!(!text.contains("advisorModel"), "{text}");
    unsafe { std::env::remove_var("CLAUDE_CONFIG_DIR") };
}

#[test]
fn an_agent_that_only_redraws_does_not_raise_an_alert() {
    let _serial = serial();
    let dir = project("redraw");
    // Espera y luego redibuja un poco (como la barra de estado de Claude mientras espera).
    std::fs::write(
        dir.join(".forge/agents.toml"),
        "[[agents]]\nid = \"fake\"\nname = \"Agente de prueba\"\ncommand = \"sleep 5; printf 'x'; sleep 60\"\n",
    )
    .unwrap();
    let mut h = app(dir);
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    h.state_mut()
        .apply(&ctx, UiCmd::OpenAgent("fake".into(), false), area);
    // Con el proyecto a la vista hasta que el shell termina de arrancar (su salida de
    // inicio, p. ej. fastfetch, no es trabajo del agente).
    wait_until(&mut h, "el shell arranca", |a| {
        ws(a).is_quiet(Duration::from_millis(1500))
    });
    h.key_press_modifiers(CMD_SHIFT, Key::H);
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(8) {
        h.run_steps(2);
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(ws(h.state()).attention(), None);
}

#[test]
fn git_panel_stages_unstages_and_commits() {
    let _serial = serial();
    let mut h = app(project("git"));
    h.key_press_modifiers(CMD_SHIFT, Key::G);
    h.run_steps(2);
    assert!(ws(h.state()).git.open, "⌘⇧G abre Git");
    wait_until(&mut h, "estado de git", |a| ws(a).git.data.is_some());
    h.run_steps(2);
    // project() deja rules.toml y main.ts preparados.
    h.get_by_label("PREPARADOS (2)"); // los títulos de sección van en mayúsculas
    h.get_by_label("Quitar todo").click();
    h.run_steps(2);
    wait_until(&mut h, "todo sin preparar", |a| {
        ws(a)
            .git
            .data
            .as_ref()
            .is_some_and(|(s, _, _)| s.files.iter().all(|f| !f.is_staged()))
    });
    h.run_steps(2);
    h.get_by_label("Preparar todo").click();
    h.run_steps(2);
    wait_until(&mut h, "todo preparado", |a| {
        ws(a)
            .git
            .data
            .as_ref()
            .is_some_and(|(s, _, _)| s.files.iter().all(|f| f.is_staged()))
    });
    h.run_steps(2);
    let message = h.get_by(|n| n.placeholder() == Some("Mensaje del commit"));
    message.focus();
    message.type_text("Primer commit");
    h.run_steps(2);
    let panels = ws(h.state()).panel_count();
    h.get_by_label_contains("Commit (2)").click();
    h.run_steps(3);
    assert_eq!(
        ws(h.state()).panel_count(),
        panels + 1,
        "git commit corre en un panel"
    );
    assert!(ws(h.state()).git.message.is_empty());
}

/// Con el cajón al mínimo, nada de un panel se sale por la derecha (ni queda tapado por el
/// borde de la ventana): lo largo se recorta y las filas de botones bajan de línea.
fn assert_inside_the_narrow_drawer(h: &Harness<'_, App>, rect: egui::Rect, what: &str) {
    let right = h.ctx.content_rect().max.x;
    let left = right - DRAWER_MIN;
    assert!(
        rect.min.x >= left - 0.5 && rect.max.x <= right + 0.5,
        "{what} se sale del cajón estrecho: {rect:?} fuera de {left}..{right}"
    );
}

/// El botón de cerrar de un cajón, por su atajo: «Cerrar (⌘⇧G)» en macOS, con Ctrl+Shift
/// en Linux y Windows.
fn close_button(h: &Harness<'_, App>, key: char) -> egui::Rect {
    h.get_by(|n| {
        n.label()
            .is_some_and(|l| l.starts_with("Cerrar (") && l.ends_with(&format!("{key})")))
    })
    .rect()
}

#[test]
fn the_git_panel_fits_a_narrow_drawer() {
    let _serial = serial();
    let dir = project("narrow-git");
    let deep = "src/una/carpeta/bastante/profunda";
    std::fs::create_dir_all(dir.join(deep)).unwrap();
    std::fs::write(
        dir.join(deep)
            .join("un-archivo-con-un-nombre-muy-largo-para-el-panel.rs"),
        "fn x() {}\n",
    )
    .unwrap();
    // Un commit (para tener rama e historial), una rama de nombre largo, un archivo
    // preparado y otros sin preparar.
    let ok = std::process::Command::new("sh")
        .args([
            "-c",
            "git commit -qm inicio && git checkout -qb feature/una-rama-con-un-nombre-largo-de-verdad \
             && echo y >> main.ts && git add main.ts && echo z >> .forge/rules.toml",
        ])
        .current_dir(&dir)
        .status()
        .unwrap()
        .success();
    assert!(ok);
    let mut h = app(dir);
    h.state_mut().drawer_width = DRAWER_MIN;
    h.key_press_modifiers(CMD_SHIFT, Key::G);
    h.run_steps(2);
    wait_until(&mut h, "estado de git", |a| ws(a).git.data.is_some());
    h.run_steps(3);
    let mut checked = 0;
    for label in [
        "Pull",
        "Push",
        "Nueva rama",
        "Preparar",
        "Descartar cambios",
        "Quitar de preparados",
        "Quitar todo",
        "Commit (1)",
        "Revisar cambios",
        "Juicio",
        "un-archivo-con-un-nombre-muy-largo-para-el-panel.rs",
    ] {
        let nodes: Vec<_> = h.query_all_by_label_contains(label).collect();
        assert!(!nodes.is_empty(), "falta {label}");
        for node in nodes {
            assert_inside_the_narrow_drawer(&h, node.rect(), label);
            checked += 1;
        }
    }
    assert!(checked >= 11);
    let close = close_button(&h, 'G');
    assert_inside_the_narrow_drawer(&h, close, "cerrar");
    let branch = h.get_by(|n| n.value().is_some_and(|v| v.contains("una-rama")));
    assert_inside_the_narrow_drawer(&h, branch.rect(), "la rama");
}

#[test]
fn the_memory_panel_fits_a_narrow_drawer() {
    let _serial = serial();
    let dir = project("narrow-memory-con-un-nombre-largo");
    let mut h = app(dir.clone());
    h.state()
        .store
        .as_ref()
        .unwrap()
        .add_memory(
            &dir,
            "decision",
            "Una decisión con un título larguísimo que no cabe en un cajón estrecho",
            "x",
            "",
            "x",
        )
        .unwrap();
    h.state_mut().drawer_width = DRAWER_MIN;
    h.key_press_modifiers(CMD_SHIFT, Key::M);
    h.run_steps(3);
    let close = close_button(&h, 'M');
    assert_inside_the_narrow_drawer(&h, close, "cerrar");
    let note = h.get_by_label_contains("Una decisión").rect();
    assert_inside_the_narrow_drawer(&h, note, "la nota");
    h.get_by_label_contains("Una decisión").click();
    h.run_steps(3);
    for label in ["Nueva nota", "Archivar", "Se ignoró", "Borrar"] {
        let rect = h.get_by_label_contains(label).rect();
        assert_inside_the_narrow_drawer(&h, rect, label);
    }
}

#[test]
fn the_file_tree_shows_folders_marks_changes_and_asks_before_the_trash() {
    let _serial = serial();
    let dir = project("files");
    std::fs::create_dir_all(dir.join("docs")).unwrap();
    std::fs::write(dir.join("docs/notas.md"), "# notas\n").unwrap();
    let mut h = app(dir.clone());
    h.get_by_label("Archivos del proyecto").click();
    h.run_steps(2);
    assert!(ws(h.state()).files.open);
    wait_until(&mut h, "árbol de archivos", |a| {
        ws(a).files.listing.contains_key("") && !ws(a).files.changes.is_empty()
    });
    h.run_steps(2);
    // main.ts está preparado en project(): sale marcado como añadido.
    assert_eq!(ws(h.state()).files.changes.get("main.ts"), Some(&'A'));
    // Cada fila tiene su nombre (clic: abre) y su menú con el clic derecho.
    h.query_all_by_label_contains("docs")
        .next()
        .unwrap()
        .click();
    h.run_steps(2);
    wait_until(&mut h, "carpeta abierta", |a| {
        ws(a).files.listing.contains_key("docs")
    });
    h.run_steps(2);
    assert!(h.query_all_by_label_contains("notas.md").next().is_some());
    // El borrado pregunta primero y cancelar no toca nada (la papelera está en el menú del
    // clic derecho, que aquí se pide directamente).
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    h.state_mut()
        .apply(&ctx, UiCmd::FilesTrashAsk("main.ts".into()), area);
    h.run_steps(2);
    assert_eq!(
        ws(h.state()).files.confirm_trash.as_deref(),
        Some("main.ts")
    );
    h.get_by_label("Cancelar").click();
    h.run_steps(2);
    assert!(ws(h.state()).files.confirm_trash.is_none());
    assert!(dir.join("main.ts").exists());
}

#[test]
fn an_open_file_follows_what_an_agent_writes_to_disk_unless_you_have_unsaved_text() {
    let _serial = serial();
    let dir = project("follow");
    assert!(
        std::process::Command::new("git")
            .args(["commit", "-qm", "base"])
            .current_dir(&dir)
            .status()
            .unwrap()
            .success()
    );
    let mut h = app(dir.clone());
    // Sin autoguardado (viene encendido): aquí importa lo que queda sin guardar.
    h.state_mut().autosave = false;
    h.get_by_label("Archivos del proyecto").click();
    h.run_steps(2);
    wait_until(&mut h, "árbol", |a| ws(a).files.listing.contains_key(""));
    let ctx = h.ctx.clone();
    h.state_mut()
        .apply_files(&ctx, UiCmd::FilesOpen("main.ts".into()));
    h.run_steps(2);
    assert!(
        ws(h.state())
            .files
            .viewer
            .as_ref()
            .unwrap()
            .marks
            .is_empty()
    );
    // Un agente escribe el archivo por fuera (con otra hora de modificación).
    let touch = |text: &str, secs: u64| {
        let path = dir.join("main.ts");
        std::fs::write(&path, text).unwrap();
        let t = std::time::SystemTime::now() + std::time::Duration::from_secs(secs);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(t)
            .unwrap();
    };
    touch("export const x = 2;\nconst y = 3;\n", 5);
    wait_until(&mut h, "el editor sigue al agente", |a| {
        ws(a).files.viewer.as_ref().is_some_and(|v| {
            v.content == "export const x = 2;\nconst y = 3;\n" && !v.marks.is_empty()
        })
    });
    // Con texto tuyo sin guardar no se pisa nada.
    ws_mut(h.state_mut()).files.viewer.as_mut().unwrap().content = "lo mío".into();
    touch("otra cosa\n", 10);
    for _ in 0..40 {
        h.run_steps(1);
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(
        ws(h.state()).files.viewer.as_ref().unwrap().content,
        "lo mío"
    );
}

#[test]
fn a_file_created_outside_shows_up_in_the_tree_long_before_the_slow_fallback() {
    let _serial = serial();
    let dir = project("watch-tree");
    let mut h = app(dir.clone());
    h.get_by_label("Archivos del proyecto").click();
    h.run_steps(2);
    wait_until(&mut h, "árbol", |a| ws(a).files.listing.contains_key(""));
    // Un agente crea un archivo: el árbol lo recoge por el aviso del sistema, sin esperar los 30 s.
    std::fs::write(dir.join("creado-por-un-agente.rs"), "fn main() {}\n").unwrap();
    let start = Instant::now();
    wait_until(&mut h, "archivo nuevo en el árbol", |a| {
        ws(a)
            .files
            .listing
            .get("")
            .is_some_and(|l| l.iter().any(|e| e.name == "creado-por-un-agente.rs"))
    });
    assert!(start.elapsed() < Duration::from_secs(10));
}

#[test]
fn clicking_a_gutter_mark_opens_the_change_and_escape_closes_it() {
    let _serial = serial();
    let dir = project("peek");
    assert!(
        std::process::Command::new("git")
            .args(["commit", "-qm", "base"])
            .current_dir(&dir)
            .status()
            .unwrap()
            .success()
    );
    let mut h = app(dir.clone());
    h.get_by_label("Archivos del proyecto").click();
    h.run_steps(2);
    wait_until(&mut h, "árbol", |a| ws(a).files.listing.contains_key(""));
    let ctx = h.ctx.clone();
    h.state_mut()
        .apply_files(&ctx, UiCmd::FilesOpen("main.ts".into()));
    h.run_steps(2);
    // Se cambia la línea y se añade otra, sin guardar: las marcas salen en vivo.
    ws_mut(h.state_mut())
        .files
        .viewer
        .as_mut()
        .expect("archivo abierto")
        .content = "export const x = 2;\nconst y = 3;\n".into();
    wait_until(&mut h, "marcas en vivo", |a| {
        ws(a)
            .files
            .viewer
            .as_ref()
            .is_some_and(|v| !v.marks.is_empty())
    });
    assert!(
        ws(h.state())
            .files
            .viewer
            .as_ref()
            .unwrap()
            .peek
            .first
            .is_none()
    );
    h.get_all_by_label("Ver el cambio")
        .next()
        .expect("franja")
        .click();
    h.run_steps(2);
    // Un solo bloque: la línea 1 cambiada y la 2 añadida.
    assert_eq!(
        ws(h.state()).files.viewer.as_ref().unwrap().peek.first,
        Some(1)
    );
    h.key_press(Key::Escape);
    h.run_steps(2);
    assert!(
        ws(h.state())
            .files
            .viewer
            .as_ref()
            .unwrap()
            .peek
            .first
            .is_none()
    );
}

#[test]
fn a_new_file_is_named_in_the_tree_created_and_opened() {
    let _serial = serial();
    let dir = project("newitem");
    let mut h = app(dir.clone());
    h.get_by_label("Archivos del proyecto").click();
    h.run_steps(2);
    wait_until(&mut h, "árbol", |a| ws(a).files.listing.contains_key(""));
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    // Se empieza a nombrar un archivo en la raíz y se crea.
    h.state_mut()
        .apply(&ctx, UiCmd::FilesNewItem("".into(), false), area);
    h.run_steps(2);
    assert!(ws(h.state()).files.new_item.is_some());
    h.state_mut().apply(
        &ctx,
        UiCmd::FilesCreate("".into(), false, "nuevo.rs".into()),
        area,
    );
    h.run_steps(2);
    assert!(dir.join("nuevo.rs").is_file());
    assert!(ws(h.state()).files.new_item.is_none());
    let v = ws(h.state())
        .files
        .viewer
        .as_ref()
        .expect("se abre el archivo nuevo");
    assert_eq!(v.path, "nuevo.rs");
    // Un nombre repetido avisa y no pisa nada: se sigue nombrando.
    std::fs::write(dir.join("nuevo.rs"), "fn main() {}").unwrap();
    h.state_mut()
        .apply(&ctx, UiCmd::FilesNewItem("".into(), true), area);
    h.state_mut().apply(
        &ctx,
        UiCmd::FilesCreate("".into(), true, "nuevo.rs".into()),
        area,
    );
    h.run_steps(2);
    assert!(ws(h.state()).files.error.is_some());
    assert!(ws(h.state()).files.new_item.is_some());
    assert!(dir.join("nuevo.rs").is_file());
    // Esc deja de nombrar.
    h.state_mut().apply(&ctx, UiCmd::FilesCancelNew, area);
    assert!(ws(h.state()).files.new_item.is_none());
    // Una carpeta nueva se crea y se despliega.
    h.state_mut()
        .apply(&ctx, UiCmd::FilesNewItem("".into(), true), area);
    h.state_mut().apply(
        &ctx,
        UiCmd::FilesCreate("".into(), true, "lib".into()),
        area,
    );
    assert!(dir.join("lib").is_dir());
    assert!(ws(h.state()).files.expanded.contains("lib"));
}

/// «Abrir en terminal» en una carpeta del explorador abre una terminal nueva dentro de ella
/// (y en un archivo, dentro de su carpeta).
#[test]
fn open_in_terminal_starts_a_shell_inside_that_folder() {
    let _serial = serial();
    let dir = project("termfolder");
    std::fs::create_dir_all(dir.join("zzcarpeta/hija")).unwrap();
    std::fs::write(dir.join("zzcarpeta/hija/a.rs"), "").unwrap();
    let mut h = app(dir.clone());
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    let before = ws(h.state()).panel_count();
    h.state_mut()
        .apply(&ctx, UiCmd::FilesOpenTerminal("zzcarpeta".into()), area);
    assert_eq!(ws(h.state()).panel_count(), before + 1, "una terminal más");
    wait_until(&mut h, "la terminal en la carpeta", |a| {
        ws(a).focused_cwd() == Some(dir.join("zzcarpeta"))
    });
    // Sobre un archivo se abre en su carpeta.
    h.state_mut().apply(
        &ctx,
        UiCmd::FilesOpenTerminal("zzcarpeta/hija/a.rs".into()),
        area,
    );
    wait_until(&mut h, "la terminal junto al archivo", |a| {
        ws(a).focused_cwd() == Some(dir.join("zzcarpeta/hija"))
    });
    // Una ruta que se sale del proyecto no abre nada.
    let count = ws(h.state()).panel_count();
    h.state_mut()
        .apply(&ctx, UiCmd::FilesOpenTerminal("../fuera".into()), area);
    assert_eq!(ws(h.state()).panel_count(), count);
}

#[test]
fn typing_a_name_in_the_tree_and_pressing_enter_creates_it() {
    let _serial = serial();
    let dir = project("typename");
    let mut h = app(dir.clone());
    h.get_by_label("Archivos del proyecto").click();
    h.run_steps(2);
    wait_until(&mut h, "árbol", |a| ws(a).files.listing.contains_key(""));
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    h.state_mut()
        .apply(&ctx, UiCmd::FilesNewItem("".into(), false), area);
    h.run_steps(3);
    h.event(egui::Event::Text("hola.txt".into()));
    h.run_steps(2);
    h.key_press(Key::Enter);
    h.run_steps(4);
    assert!(dir.join("hola.txt").is_file(), "Intro crea el archivo");
    assert!(ws(h.state()).files.new_item.is_none());
    // Un nombre repetido avisa y se puede corregir sin tocar el ratón: sigue con el foco.
    h.state_mut()
        .apply(&ctx, UiCmd::FilesNewItem("".into(), false), area);
    h.run_steps(3);
    h.event(egui::Event::Text("hola.txt".into()));
    h.run_steps(2);
    h.key_press(Key::Enter);
    h.run_steps(3);
    assert!(ws(h.state()).files.error.is_some());
    h.event(egui::Event::Text("2".into()));
    h.run_steps(2);
    assert_eq!(
        ws(h.state())
            .files
            .new_item
            .as_ref()
            .map(|d| d.name.as_str()),
        Some("hola.txt2")
    );
    // Esc con el foco en la casilla cancela.
    h.key_press(Key::Escape);
    h.run_steps(3);
    assert!(ws(h.state()).files.new_item.is_none());
}

#[test]
fn renaming_in_the_tree_keeps_the_open_file_and_its_unsaved_text() {
    let _serial = serial();
    let dir = project("rename");
    std::fs::create_dir_all(dir.join("docs")).unwrap();
    std::fs::write(dir.join("docs/notas.md"), "# Notas\n").unwrap();
    let mut h = app(dir.clone());
    // Sin autoguardado (viene encendido): aquí importa lo que queda sin guardar.
    h.state_mut().autosave = false;
    h.get_by_label("Archivos del proyecto").click();
    h.run_steps(2);
    wait_until(&mut h, "árbol", |a| ws(a).files.listing.contains_key(""));
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    // Archivo abierto con texto sin guardar, renombrado desde la fila del árbol con Intro.
    h.state_mut()
        .apply(&ctx, UiCmd::FilesOpen("main.ts".into()), area);
    h.state_mut().workspaces[0]
        .files
        .viewer
        .as_mut()
        .unwrap()
        .content
        .push_str("// sin guardar\n");
    h.state_mut()
        .apply(&ctx, UiCmd::FilesRenameStart("main.ts".into()), area);
    h.run_steps(3);
    let r = ws(h.state()).files.renaming.as_ref().expect("renombrando");
    assert_eq!(r.name, "main.ts", "empieza con el nombre de ahora");
    ws_mut(h.state_mut()).files.renaming.as_mut().unwrap().name = "app.ts".into();
    h.run_steps(2);
    h.key_press(Key::Enter);
    h.run_steps(4);
    assert!(dir.join("app.ts").is_file());
    assert!(!dir.join("main.ts").exists());
    assert!(ws(h.state()).files.renaming.is_none());
    let v = ws(h.state()).files.viewer.as_ref().expect("sigue abierto");
    assert_eq!(v.path, "app.ts");
    assert!(
        v.content.ends_with("// sin guardar\n"),
        "no pierde lo escrito"
    );
    // Se guarda con la ruta nueva (la fecha del archivo no cambió al renombrarlo).
    h.state_mut().apply(&ctx, UiCmd::FilesSave, area);
    assert!(
        std::fs::read_to_string(dir.join("app.ts"))
            .unwrap()
            .ends_with("// sin guardar\n")
    );
    // Una carpeta con un archivo abierto dentro y desplegada: todo sigue la nueva ruta.
    h.state_mut()
        .apply(&ctx, UiCmd::FilesToggleDir("docs".into()), area);
    h.state_mut()
        .apply(&ctx, UiCmd::FilesOpen("docs/notas.md".into()), area);
    h.state_mut().apply(
        &ctx,
        UiCmd::FilesRename("docs".into(), "guias".into()),
        area,
    );
    h.run_steps(2);
    assert!(dir.join("guias/notas.md").is_file());
    let files = &ws(h.state()).files;
    assert_eq!(files.viewer.as_ref().unwrap().path, "guias/notas.md");
    assert!(files.expanded.contains("guias") && !files.expanded.contains("docs"));
    // Un nombre que ya existe avisa y la casilla sigue abierta; Esc la cierra.
    h.state_mut()
        .apply(&ctx, UiCmd::FilesRenameStart("app.ts".into()), area);
    h.state_mut().apply(
        &ctx,
        UiCmd::FilesRename("app.ts".into(), "guias".into()),
        area,
    );
    assert!(ws(h.state()).files.error.is_some());
    assert!(dir.join("app.ts").is_file());
    assert!(
        ws(h.state()).files.renaming.is_some(),
        "la casilla sigue abierta"
    );
    // Intro con el mismo nombre no es un error: se cierra.
    h.state_mut().apply(
        &ctx,
        UiCmd::FilesRename("app.ts".into(), "app.ts".into()),
        area,
    );
    assert!(ws(h.state()).files.renaming.is_none());
    assert!(ws(h.state()).files.error.is_none());
    h.state_mut()
        .apply(&ctx, UiCmd::FilesRenameStart("app.ts".into()), area);
    // Renombrar desde una búsqueda limpia la búsqueda para que se vea la casilla.
    ws_mut(h.state_mut()).files.search = "app".into();
    h.state_mut()
        .apply(&ctx, UiCmd::FilesRenameStart("app.ts".into()), area);
    assert!(ws(h.state()).files.search.is_empty());
    h.state_mut().apply(&ctx, UiCmd::FilesCancelRename, area);
    assert!(ws(h.state()).files.renaming.is_none());
}

#[test]
fn a_file_opens_beside_the_tree_is_edited_saved_and_its_changes_are_shown() {
    let _serial = serial();
    let dir = project("editor");
    std::fs::write(dir.join("notas.md"), "# Titulo\n- uno\n").unwrap();
    let mut h = app(dir.clone());
    // Sin autoguardado (viene encendido): aquí se prueba guardar a mano y lo pendiente.
    h.state_mut().autosave = false;
    h.get_by_label("Archivos del proyecto").click();
    h.run_steps(2);
    wait_until(&mut h, "árbol", |a| ws(a).files.listing.contains_key(""));
    h.run_steps(2);
    h.query_all_by_label_contains("main.ts")
        .next()
        .unwrap()
        .click();
    h.run_steps(3);
    let v = ws(h.state()).files.viewer.as_ref().expect("visor abierto");
    assert_eq!(v.path, "main.ts");
    assert_eq!(v.content, "export const x = 1;\n");
    assert!(
        h.query_by_label("Editar").is_none(),
        "el editor está abierto directamente, sin un modo Editar redundante"
    );
    // Editar a mano y guardar con ⌘S (sin botón: el punto del título avisa de lo pendiente).
    h.state_mut().workspaces[0]
        .files
        .viewer
        .as_mut()
        .unwrap()
        .content = "export const x = 2;\n".into();
    h.run_steps(2);
    assert!(
        h.query_by_label_contains("Guardar").is_none(),
        "ya no hay botón de guardar"
    );
    h.key_press_modifiers(CMD, Key::S);
    h.run_steps(2);
    assert_eq!(
        std::fs::read_to_string(dir.join("main.ts")).unwrap(),
        "export const x = 2;\n"
    );
    // La pestaña de cambios enseña lo editado.
    h.get_by_label("Cambios").click();
    h.run_steps(2);
    let diff = &ws(h.state()).files.viewer.as_ref().unwrap().diff;
    assert!(diff.contains("+export const x = 2;"), "{diff}");
    // Otro clic en «Cambios» vuelve al editor.
    h.get_by_label("Cambios").click();
    h.run_steps(2);
    assert_eq!(
        ws(h.state()).files.viewer.as_ref().unwrap().mode,
        crate::app::files_panel::ViewMode::Edit,
        "de los cambios se vuelve al editor"
    );
    // Con cambios sin guardar, abrir otro archivo lo abre en otra pestaña: el primero sigue
    // abierto con lo suyo, y cerrarlo es lo que pregunta.
    h.state_mut().workspaces[0]
        .files
        .viewer
        .as_mut()
        .unwrap()
        .content
        .push_str("// sin guardar\n");
    h.run_steps(2);
    h.query_all_by_label_contains("notas.md")
        .next()
        .unwrap()
        .click();
    h.run_steps(2);
    let v = ws(h.state()).files.viewer.as_ref().unwrap();
    assert_eq!(v.path, "notas.md");
    assert_eq!(
        v.mode,
        crate::app::files_panel::ViewMode::Edit,
        "un .md se abre para editar, como cualquier texto"
    );
    assert!(
        h.query_by_label("Vista previa").is_none(),
        "no hay vista previa: todo se edita directamente"
    );
    assert!(
        ws(h.state())
            .files
            .parked
            .iter()
            .any(|p| p.path == "main.ts" && p.unsaved())
    );
    h.get_by_label("Cerrar main.ts").click();
    h.run_steps(2);
    assert_eq!(ws(h.state()).files.viewer.as_ref().unwrap().path, "main.ts");
    h.get_by_label("Descartar cambios").click();
    h.run_steps(3);
    assert_eq!(
        ws(h.state()).files.viewer.as_ref().unwrap().path,
        "notas.md"
    );
    assert!(ws(h.state()).files.parked.is_empty());
    assert_eq!(
        std::fs::read_to_string(dir.join("main.ts")).unwrap(),
        "export const x = 2;\n"
    );
}

#[test]
fn settings_open_from_the_sidebar_footer_and_the_sidebar_becomes_their_index() {
    let _serial = serial();
    let mut h = app(project("settingsnav"));
    // Guard y Memoria ya no están en la barra lateral (están arriba); Planes sí; Ajustes, abajo.
    assert_eq!(h.query_all_by_label("Memoria").count(), 0);
    // Planes no está en la barra lateral: tiene su icono arriba.
    assert_eq!(h.query_all_by_label("Planes").count(), 0);
    h.get_by_label("Ajustes").click();
    h.run_steps(3);
    assert!(h.state().settings_open);
    // La barra lateral muestra las secciones y «Volver»; elegir una cambia la página.
    h.get_by_label("Agentes").click();
    h.run_steps(3);
    h.get_by_label("CÓMO TRABAJAN"); // título de la sección dentro de Agentes
    h.get_by_label("Este proyecto").click();
    h.run_steps(3);
    assert!(h.query_all_by_label("CÓMO TRABAJAN").next().is_none());
    h.get_by_label("Volver").click();
    h.run_steps(3);
    assert!(!h.state().settings_open);
    // Planes se abre desde su icono de arriba.
    h.query_all_by_label_contains("Planes")
        .next()
        .expect("botón de Planes")
        .click();
    h.run_steps(3);
    assert!(ws(h.state()).ideas.open);
}

#[test]
fn accepting_edits_is_chosen_in_settings_and_remembered() {
    let _serial = serial();
    let mut h = app(project("workdefaults"));
    h.key_press_modifiers(CMD, Key::Comma);
    h.run_steps(3);
    let accept = |h: &Harness<'_, App>| h.state().store.as_ref().unwrap().accept_edits();
    assert!(!accept(&h), "apagado de serie");
    h.get_by_label("Aceptar ediciones sin preguntar").click();
    h.run_steps(3);
    assert!(accept(&h));
    h.get_by_label("Aceptar ediciones sin preguntar").click();
    h.run_steps(3);
    assert!(!accept(&h));
}

#[test]
fn the_last_welcome_step_offers_the_work_choices() {
    let _serial = serial();
    let mut h = app(project("welcomework"));
    h.state_mut().welcome = Some(4); // el último paso
    h.run_steps(3);
    h.get_by_label("Cómo quieres trabajar");
    h.get_by_label("Aceptar ediciones sin preguntar").click();
    h.run_steps(3);
    assert!(h.state().store.as_ref().unwrap().accept_edits());
    h.get_by_label("Empezar").click();
    h.run_steps(3);
    assert!(h.state().welcome.is_none());
}

#[test]
fn welcome_tour_runs_once_and_is_remembered() {
    let _serial = serial();
    let mut h = app(project("welcome"));
    h.state_mut().welcome = Some(0); // como la primera vez en la app real
    h.run_steps(2);
    h.get_by_label("Bienvenido a Forge");
    for _ in 0..3 {
        h.get_by_label("Siguiente").click();
        h.run_steps(2);
    }
    h.get_by_label("Guard y Git");
    h.get_by_label("Siguiente").click();
    h.run_steps(2);
    h.get_by_label("Cómo quieres trabajar");
    h.get_by_label("Empezar").click();
    h.run_steps(2);
    assert_eq!(h.state().welcome, None);
    let welcomed = h
        .state()
        .store
        .as_ref()
        .unwrap()
        .setting("welcomed")
        .unwrap();
    assert_eq!(welcomed.as_deref(), Some("1"), "no vuelve a salir");
}

#[test]
fn update_pill_shows_in_the_toolbar_and_follows_the_download() {
    let _serial = serial();
    let mut h = app(project("update"));
    assert!(h.query_by_label_contains("Actualizar Forge").is_none());
    let release = forge_core::updates::Release {
        tag: "v9.9.9".into(),
        page: "https://example.invalid".into(),
        dmg: None,
        checksum: None,
    };
    *h.state().update.lock().unwrap() = Some(super::update::Update::Available(release));
    h.run_steps(2);
    h.get_by_label_contains("Actualizar Forge");
    *h.state().update.lock().unwrap() = Some(super::update::Update::Downloading);
    h.run_steps(2);
    h.get_by_label_contains("Descargando…");
    // Búsqueda a mano: "Buscando…" y, sin novedades, "Forge está al día" unos segundos.
    *h.state().update.lock().unwrap() = Some(super::update::Update::Checking);
    h.run_steps(2);
    h.get_by_label_contains("Buscando…");
    let now = std::time::Instant::now();
    *h.state().update.lock().unwrap() = Some(super::update::Update::UpToDate(now));
    h.run_steps(2);
    h.get_by_label_contains("Forge está al día");
    let old = now - Duration::from_secs(10);
    *h.state().update.lock().unwrap() = Some(super::update::Update::UpToDate(old));
    h.run_steps(2);
    assert!(
        h.query_by_label_contains("Forge está al día").is_none(),
        "se va sola"
    );
    // Lista para reiniciar; fuera de un .app (tests) el clic no cierra nada.
    let staged = PathBuf::from("/tmp/forge-update-test/Forge.app");
    *h.state().update.lock().unwrap() = Some(super::update::Update::Ready(staged.clone()));
    h.run_steps(2);
    h.get_by_label_contains("Reiniciar para actualizar").click();
    h.run_steps(2);
    assert_eq!(
        h.state().update_state(),
        Some(super::update::Update::Ready(staged))
    );
}

/// Lo que se escribe en un campo de un panel (nota, idea, commit…) no llega a la terminal;
/// al salir del campo, o tras pulsar un botón, la terminal vuelve a recibir el teclado.
#[test]
fn typing_in_a_panel_field_does_not_reach_the_terminal() {
    let _serial = serial();
    let mut h = app(project("focus"));
    wait_until(&mut h, "shell listo", |a| {
        ws(a).is_quiet(Duration::from_millis(500))
    });
    h.key_press_modifiers(CMD_SHIFT, Key::M);
    h.run_steps(3);
    h.get_by_label_contains("Nueva nota").click();
    h.run_steps(3);
    // Como una persona: primero el clic en el campo, después escribe.
    h.get_by(|n| n.placeholder() == Some("Título")).focus();
    h.run_steps(3);
    h.get_by(|n| n.placeholder() == Some("Título"))
        .type_text("zzsolonota");
    h.run_steps(3);
    std::thread::sleep(Duration::from_millis(500));
    h.run_steps(3);
    assert!(
        !ws(h.state()).shell_text().contains("zzsolonota"),
        "el texto de la nota llegó a la terminal"
    );
    // Un clic fuera del campo (aquí un botón) lo suelta, y el botón no se queda el teclado.
    h.get_by_label_contains("Forge Memory · memoria del proyecto")
        .click();
    h.run_steps(3);
    h.event(egui::Event::Text("echo zzterm$((40+2))".into()));
    h.key_press(Key::Enter);
    wait_until(&mut h, "la terminal recibe el teclado", |a| {
        ws(a).shell_text().contains("zzterm42")
    });
    assert!(!ws(h.state()).shell_text().contains("zzsolonota"));
}

/// Seleccionar arrastrando por encima del borde desplaza la terminal hacia el historial y
/// la selección sigue creciendo; al soltar aparece "Copiar".
#[test]
#[cfg_attr(windows, ignore = "types `seq`, which PowerShell doesn't have")]
fn dragging_a_selection_past_the_edge_scrolls_and_offers_copy() {
    let _serial = serial();
    let mut h = app(project("select"));
    wait_until(&mut h, "shell listo", |a| {
        ws(a).is_quiet(Duration::from_millis(500))
    });
    h.event(egui::Event::Text("clear; seq 1 300".into()));
    h.key_press(Key::Enter);
    // "300" ya sale en el comando escrito: esperar a la salida completa y a que se calme.
    wait_until(&mut h, "salida larga", |a| {
        ws(a).shell_text().contains("\n299\n") && ws(a).is_quiet(Duration::from_millis(300))
    });
    let inside = egui::pos2(700.0, 500.0);
    let press = |pressed| egui::Event::PointerButton {
        pos: inside,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    };
    h.event(egui::Event::PointerMoved(inside));
    h.event(press(true));
    h.run_steps(2);
    h.event(egui::Event::PointerMoved(inside + Vec2::new(40.0, -40.0)));
    h.run_steps(2);
    // Fuera, por encima de la terminal: se desplaza sola mientras se mantiene ahí.
    h.event(egui::Event::PointerMoved(egui::pos2(700.0, 20.0)));
    for _ in 0..20 {
        h.run_steps(1);
        std::thread::sleep(Duration::from_millis(45));
    }
    let (offset, selected) = ws(h.state()).shell_view();
    assert!(
        offset > 20,
        "no se desplazó al arrastrar fuera (offset {offset})"
    );
    let selected = selected.unwrap_or_default();
    assert!(
        selected.lines().count() > 40,
        "la selección no siguió al desplazamiento: {} líneas",
        selected.lines().count()
    );
    h.event(egui::Event::PointerButton {
        pos: egui::pos2(700.0, 20.0),
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: Modifiers::NONE,
    });
    h.run_steps(3);
    h.get_by_label_contains("Copiar").click();
    h.run_steps(2);
    h.get_by_label_contains("Copiado");
}

/// Con una app que captura el ratón (Claude Code), arrastrar selecciona igual para ⌘C.
#[test]
#[cfg_attr(windows, ignore = "types `printf`, which PowerShell doesn't have")]
fn dragging_selects_even_when_the_app_captures_the_mouse() {
    let _serial = serial();
    let mut h = app(project("select-mouse"));
    wait_until(&mut h, "shell listo", |a| {
        ws(a).is_quiet(Duration::from_millis(500))
    });
    // 1000h: la app pide los clics del ratón, como hacen los programas de pantalla completa.
    h.event(egui::Event::Text(
        "clear; printf '\\e[?1000h'; seq 1 60".into(),
    ));
    h.key_press(Key::Enter);
    wait_until(&mut h, "salida", |a| {
        ws(a).shell_text().contains("\n59\n") && ws(a).is_quiet(Duration::from_millis(300))
    });
    let (from, to) = (egui::pos2(700.0, 500.0), egui::pos2(400.0, 300.0));
    let button = |pos, pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    };
    h.event(egui::Event::PointerMoved(from));
    h.event(button(from, true));
    h.run_steps(2);
    for k in 1..=4 {
        h.event(egui::Event::PointerMoved(
            from + (to - from) * k as f32 / 4.0,
        ));
        h.run_steps(1);
    }
    h.event(button(to, false));
    h.run_steps(3);
    let selected = ws(h.state()).shell_view().1.unwrap_or_default();
    assert!(
        selected.chars().any(|c| c.is_ascii_digit()),
        "no seleccionó: {selected:?}"
    );
    // Se copia al soltar: la app, al redibujar, borraría la selección antes del ⌘C.
    h.get_by_label_contains("Copiado");
}

/// Mientras se escribe una ruta, la terminal sugiere carpetas sin distinguir mayúsculas y
/// Tab escribe la elegida. (El zsh de Forge manda la línea en una secuencia invisible; aquí
/// la imprime el propio shell para no depender de su configuración.)
#[test]
#[cfg_attr(
    windows,
    ignore = "folder suggestions while typing come from Forge's zsh (OSC 7777)"
)]
fn typing_a_path_suggests_folders_and_tab_completes() {
    let _serial = serial();
    let dir = project("suggest");
    std::fs::create_dir_all(dir.join("Programar")).unwrap();
    std::fs::create_dir_all(dir.join("proyectos")).unwrap();
    let mut h = app(dir.clone());
    wait_until(&mut h, "shell listo", |a| {
        ws(a).is_quiet(Duration::from_millis(500))
    });
    let osc = format!("printf '\\e]7777;cd progr\\x1f{}\\a'", dir.display());
    h.event(egui::Event::Text(osc));
    h.key_press(Key::Enter);
    wait_until(&mut h, "lista de sugerencias", |a| {
        ws(a).shell_text().contains("printf") && a.workspaces[0].panel_count() > 0
    });
    for _ in 0..20 {
        h.run_steps(2);
        if h.query_by_label("Programar/").is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    h.get_by_label("Programar/");
    assert!(
        h.query_by_label("proyectos/").is_none(),
        "no empieza ni contiene «progr»"
    );
    h.key_press(Key::Tab);
    // (zsh-autosuggestions puede pintar texto fantasma detrás de lo escrito)
    wait_until(&mut h, "Tab escribe la carpeta", |a| {
        ws(a).shell_text().contains("Programar/")
    });
    assert!(
        h.query_by_label("Programar/").is_none(),
        "la lista se cierra al aceptar"
    );
    // Tab no se lleva el foco a otro control: la terminal sigue recibiendo el teclado.
    h.event(egui::Event::Text("zzsigo".into()));
    wait_until(&mut h, "la terminal sigue con el teclado", |a| {
        ws(a).shell_text().contains("zzsigo")
    });
}

/// Al dividir (⌘D) el foco pasa a la terminal nueva y es ella la que recibe el teclado
/// (la anterior suelta el foco).
#[test]
fn a_new_split_terminal_receives_the_keyboard() {
    let _serial = serial();
    let mut h = app(project("split-focus"));
    wait_until(&mut h, "shell listo", |a| {
        ws(a).is_quiet(Duration::from_millis(500))
    });
    h.key_press_modifiers(CMD, Key::D);
    wait_until(&mut h, "dos terminales listas", |a| {
        ws(a).panel_count() == 2 && ws(a).is_quiet(Duration::from_millis(500))
    });
    h.event(egui::Event::Text("echo zznueva$((40+2))".into()));
    h.key_press(Key::Enter);
    wait_until(&mut h, "la terminal nueva recibe el teclado", |a| {
        ws(a).shell_text().contains("zznueva42")
    });
}

/// Con un panel maximizado, la cabecera lista los demás: se salta a otro (también
/// maximizado) o se vuelven a mostrar todos.
#[test]
fn maximized_panel_lists_the_hidden_ones() {
    let _serial = serial();
    let mut h = app(project("maximize"));
    h.run_steps(3);
    h.key_press_modifiers(CMD, Key::D);
    h.run_steps(3);
    assert_eq!(ws(h.state()).panel_count(), 2);
    h.key_press_modifiers(CMD, Key::Enter);
    h.run_steps(3);
    let first = ws(h.state()).maximized().expect("⌘Enter maximiza");
    h.get_by_label("Paneles ocultos (1)").click();
    h.run_steps(3);
    // La otra terminal, en el desplegable: maximizarla en su lugar.
    h.get_by_label_contains(crate::theme::icon::TERMINAL_WINDOW)
        .click();
    h.run_steps(3);
    let second = ws(h.state()).maximized().expect("sigue maximizado");
    assert_ne!(first, second, "se maximizó el otro panel");
    h.get_by_label("Paneles ocultos (1)").click();
    h.run_steps(3);
    h.get_by_label_contains("Mostrar todos").click();
    h.run_steps(3);
    assert_eq!(ws(h.state()).maximized(), None, "vuelven a verse todos");
}

/// Un plan del backlog que ya tiene fases ofrece «Empezar con {agente}» (sin fases, el de
/// siempre: «Planificar con…»).
#[test]
fn a_planned_backlog_item_offers_to_start_it_with_an_agent() {
    use forge_core::ideas::Phase;
    let _serial = serial();
    let dir = project("start-plan");
    let mut h = app(dir.clone());
    // Un agente que sabe planificar, instalado (simulado): el CI no tiene ninguno. Tras la
    // detección de fondo, que si no lo pisa con «no instalado».
    wait_until(&mut h, "detección de agentes", |a| {
        !a.detecting.load(std::sync::atomic::Ordering::SeqCst)
    });
    for program in ["claude", "codex"] {
        h.state().agents.lock().unwrap().insert(
            program.into(),
            forge_core::agents::Detection {
                path: Some(format!("/bin/{program}").into()),
                version: None,
            },
        );
    }
    h.state_mut()
        .db(|s| {
            s.add_plan(
                Some(&dir),
                "Carrito offline",
                "",
                &[Phase::new("Sincronizar")],
                "x",
            )
        })
        .unwrap();
    h.state_mut()
        .db(|s| s.add_idea(Some(&dir), "Exportar a CSV", "", "x"))
        .unwrap();
    h.key_press_modifiers(CMD_SHIFT, Key::I);
    h.run_steps(4);
    // Qué agente (el de la terminal enfocada o el de serie) lo prueba `planner_agent`.
    h.get_by_label_contains("Empezar con");
    h.get_by_label_contains("Planificar con");
}

/// Un plan en curso: la fase 1 hecha y la 2 por hacer, con rama.
fn plan_to_continue(h: &mut Harness<'static, App>, dir: &std::path::Path) -> i64 {
    use forge_core::ideas::Phase;
    let mut done = Phase::new("Preparar");
    done.status = "done".into();
    let mut next = Phase::new("Sincronizar zzcarrito");
    next.status = "doing".into();
    next.branch = Some("feat/zzsync".into());
    h.state_mut()
        .db(|s| s.add_plan(Some(dir), "Carrito offline", "", &[done, next], "x"))
        .unwrap()
}

/// «Continuar con esta fase» (plan #320, fase 2): solo en las fases sin terminar, y escribe
/// en la terminal activa qué fase seguir (con su rama) y pulsa Enter. Vale para cualquier
/// agente: es texto en la terminal.
#[test]
fn continue_phase_types_the_phase_into_the_active_terminal() {
    let _serial = serial();
    let dir = project("continue-phase");
    let mut h = app(dir.clone());
    let plan = plan_to_continue(&mut h, &dir);
    wait_until(&mut h, "shell listo", |a| {
        ws(a).is_quiet(Duration::from_millis(500))
    });
    h.key_press_modifiers(CMD_SHIFT, Key::I);
    h.run_steps(4);
    assert_eq!(
        h.query_all_by_label_contains("Continuar con esta fase")
            .count(),
        1,
        "solo la fase sin terminar lo ofrece"
    );
    h.get_by_label_contains("Continuar con esta fase").click();
    h.run_steps(2);
    let expected = super::ideas_panel::continue_phase_text(
        plan,
        1,
        "Sincronizar zzcarrito",
        Some("feat/zzsync"),
    );
    assert!(expected.contains(&format!("#{plan}")), "{expected}");
    assert!(expected.contains("feat/zzsync"), "{expected}");
    // La línea puede partirse en filas de la terminal (un prompt largo, como el del CI de
    // macOS, parte hasta la rama): se juntan las filas y se buscan trozos cortos.
    wait_until(&mut h, "el texto llega a la terminal", |a| {
        let text = ws(a).shell_text().replace('\n', "");
        text.contains("zzcarrito") && text.contains("feat/zzsync")
    });
    assert!(h.state().error.is_none());
}

/// Cada fase dice «Plan #X · Fase N» (plan #322, fase 1), también con el panel estrecho
/// (compacto, sin la línea «#id · origen · hace…»), y un clic copia ese texto.
#[test]
fn each_phase_shows_its_plan_and_phase_number_and_copies_it() {
    for (name, size) in [
        ("phase-ref-wide", [1280.0, 800.0]),
        ("phase-ref-narrow", [420.0, 800.0]),
    ] {
        let _serial = serial();
        let dir = project(name);
        let mut h = app_sized(dir.clone(), size);
        let plan = plan_to_continue(&mut h, &dir);
        h.key_press_modifiers(CMD_SHIFT, Key::I);
        h.run_steps(4);
        let narrow = size[0] < 1000.0;
        // Estrecho de verdad: sin la línea de metadatos del plan.
        assert_eq!(
            h.query_all_by_label_contains(&format!("#{plan} · x ·"))
                .count(),
            usize::from(!narrow),
            "{name}: la línea de metadatos solo se ve con el panel ancho"
        );
        for phase in [1, 2] {
            let text = super::ideas_panel::phase_ref(plan, phase);
            assert!(text.contains(&format!("#{plan}")), "{text}");
            assert_eq!(
                h.query_all_by_label(&text).count(),
                1,
                "{name}: la fase {phase} muestra «{text}»"
            );
        }
        let text = super::ideas_panel::phase_ref(plan, 2);
        h.get_by_label(&text).click();
        h.step();
        let copied = h
            .output()
            .platform_output
            .commands
            .iter()
            .any(|c| matches!(c, egui::OutputCommand::CopyText(t) if *t == text));
        assert!(copied, "{name}: el clic copia «{text}»");
    }
}

/// Sin terminal activa (el panel enfocado es un proceso), se avisa y no se escribe nada.
#[test]
fn continue_phase_without_an_active_terminal_says_so() {
    let _serial = serial();
    let dir = project("continue-phase-none");
    std::fs::write(
        dir.join(".forge/project.toml"),
        "[[processes]]\nid = \"api\"\nname = \"API\"\ncommand = \"sleep 30\"\n",
    )
    .unwrap();
    let mut h = app(dir.clone());
    plan_to_continue(&mut h, &dir);
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    h.state_mut()
        .apply(&ctx, UiCmd::ShowProcess("api".into()), area);
    h.key_press_modifiers(CMD_SHIFT, Key::I);
    h.run_steps(4);
    h.get_by_label_contains("Continuar con esta fase").click();
    h.run_steps(2);
    assert_eq!(
        h.state().error.as_deref(),
        Some(super::ideas_panel::no_active_terminal().as_str())
    );
    h.run_steps(4);
    assert!(!ws(h.state()).shell_text().contains("zzcarrito"));
}

/// "Planificar con…": sin el agente abierto se abre con la petición como primer mensaje;
/// con él abierto, se le escribe en su panel (sin abrir otro).
#[test]
fn asking_an_agent_opens_it_with_the_prompt_or_writes_to_it() {
    let _serial = serial();
    let dir = project("ask-agent");
    // PowerShell: echo saca cada argumento en su línea; Write-Host los junta.
    let echo = if cfg!(windows) { "Write-Host" } else { "echo" };
    std::fs::write(
        dir.join(".forge/agents.toml"),
        format!(
            "[[agents]]\nid = \"fake\"\nname = \"Agente de prueba\"\ncommand = \"{echo} pedido:\"\n"
        ),
    )
    .unwrap();
    let mut h = app(dir);
    wait_until(&mut h, "shell listo", |a| {
        ws(a).is_quiet(Duration::from_millis(500))
    });
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    h.state_mut().workspaces[0].ask_agent(&ctx, "fake", "planifica la idea 7", area);
    wait_until(&mut h, "se abre el agente con la petición", |a| {
        ws(a).panel_count() == 2 && ws(a).shell_text().contains("pedido: planifica la idea 7")
    });
    let second = if cfg!(windows) {
        "Write-Host zzsegunda$(40+2)"
    } else {
        "echo zzsegunda$((40+2))"
    };
    h.state_mut().workspaces[0].ask_agent(&ctx, "fake", second, area);
    wait_until(&mut h, "se escribe en el panel abierto", |a| {
        ws(a).shell_text().contains("zzsegunda42")
    });
    assert_eq!(ws(h.state()).panel_count(), 2, "no abre otro panel");
}

/// «Revisar»: el revisor se abre en un panel nuevo con la fase por revisar, aunque ya haya otro
/// panel del mismo agente trabajando (a ese no se le escribe: sigue con lo suyo).
#[test]
fn a_reviewer_opens_in_its_own_panel_next_to_the_agent_that_works() {
    let _serial = serial();
    let dir = project("review-agent");
    let echo = if cfg!(windows) { "Write-Host" } else { "echo" };
    std::fs::write(
        dir.join(".forge/agents.toml"),
        format!(
            "[[agents]]\nid = \"fake\"\nname = \"Agente de prueba\"\ncommand = \"{echo} pedido:\"\n"
        ),
    )
    .unwrap();
    let mut h = app(dir);
    wait_until(&mut h, "shell listo", |a| {
        ws(a).is_quiet(Duration::from_millis(500))
    });
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    h.state_mut().workspaces[0].ask_agent(&ctx, "fake", "trabaja", area);
    wait_until(&mut h, "el agente trabaja", |a| {
        ws(a).panel_count() == 2 && ws(a).shell_text().contains("pedido: trabaja")
    });
    h.state_mut().workspaces[0].review_agent(&ctx, "fake", "revisa-la-fase", area);
    wait_until(&mut h, "el revisor tiene su panel", |a| {
        ws(a).panel_count() == 3 && ws(a).shell_text().contains("pedido: revisa-la-fase")
    });
}

/// El revisor se mete como pestaña en otro panel y se vuelve a sacar a uno aparte desde su
/// cabecera, sin cerrar su proceso ni perder lo que escribió.
#[test]
fn a_reviewer_goes_into_another_panel_as_a_tab_and_back_out() {
    let _serial = serial();
    let dir = project("review-tab-toggle");
    let echo = if cfg!(windows) { "Write-Host" } else { "echo" };
    std::fs::write(
        dir.join(".forge/agents.toml"),
        format!(
            "[[agents]]\nid = \"fake\"\nname = \"Agente de prueba\"\ncommand = \"{echo} pedido:\"\n"
        ),
    )
    .unwrap();
    let mut h = app(dir);
    wait_until(&mut h, "shell listo", |a| {
        ws(a).is_quiet(Duration::from_millis(500))
    });
    let first = ws(h.state()).focused();
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    h.state_mut().workspaces[0].review_agent(&ctx, "fake", "revisa-la-fase", area);
    wait_until(&mut h, "el revisor tiene su panel", |a| {
        ws(a).slots().len() == 2 && ws(a).shell_text().contains("pedido: revisa-la-fase")
    });
    let reviewer = ws(h.state()).focused();
    let pids = |a: &App| {
        let mut pids = ws(a).pids();
        pids.sort();
        pids
    };
    let before = pids(h.state());
    let name = ws(h.state()).tab_name(first);

    // Meterlo como pestaña del otro panel: un solo hueco con las dos terminales.
    h.get_by_label(forge_core::tr!("Poner como pestaña de otro panel"))
        .click();
    h.run_steps(3);
    h.get_by_label(&forge_core::tr!("Como pestaña de «{p0}»", p0 = name))
        .click();
    h.run_steps(3);
    assert_eq!(ws(h.state()).slots(), vec![reviewer], "un solo hueco");
    assert_eq!(ws(h.state()).panel_tabs(first), vec![first, reviewer]);
    assert_eq!(ws(h.state()).focused(), reviewer, "el revisor a la vista");
    assert_eq!(pids(h.state()), before, "ningún proceso se cierra");
    assert!(
        ws(h.state())
            .shell_text()
            .contains("pedido: revisa-la-fase")
    );

    // Sacarlo otra vez: vuelve a su propio panel, junto al otro.
    h.get_by_label(forge_core::tr!("Sacar a un panel aparte"))
        .click();
    h.run_steps(3);
    let mut slots = ws(h.state()).slots();
    slots.sort();
    assert_eq!(slots, vec![first, reviewer], "dos huecos otra vez");
    assert_eq!(ws(h.state()).panel_tabs(reviewer), vec![reviewer]);
    assert_eq!(ws(h.state()).panel_tabs(first), vec![first]);
    assert_eq!(ws(h.state()).focused(), reviewer);
    assert_eq!(pids(h.state()), before, "ningún proceso se cierra");
    assert_eq!(
        ws(h.state()).review_panel_count(),
        1,
        "sigue siendo revisor"
    );
    assert!(
        ws(h.state())
            .shell_text()
            .contains("pedido: revisa-la-fase")
    );
}

/// Los comentarios de una revisión salen en el panel de planes y se resuelven, reabren y
/// borran desde él.
#[test]
fn review_comments_reach_the_plans_panel_and_can_be_resolved_reopened_and_deleted() {
    use forge_core::ideas::{NewComment, Phase};
    let _serial = serial();
    let dir = project("review-comments");
    let mut h = app(dir);
    let path = ws(h.state()).project.path.clone();
    let plan = h
        .state_mut()
        .db(|s| s.add_plan(Some(&path), "Plan", "", &[Phase::new("Uno")], "claude-code"))
        .unwrap();
    let comment = h
        .state_mut()
        .db(|s| {
            s.add_review_comment(
                Some(&path),
                plan,
                0,
                NewComment {
                    text: "Falta validar la entrada",
                    file: Some("src/a.rs"),
                    line: Some(42),
                },
                "codex",
            )
        })
        .unwrap();
    ws_mut(h.state_mut()).ideas.open = true;
    ws_mut(h.state_mut()).ideas.dirty = true;
    wait_until(&mut h, "el comentario llega al panel", |a| {
        ws(a)
            .ideas
            .comments
            .iter()
            .any(|c| c.text.contains("validar"))
    });
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    let status = |a: &App| ws(a).ideas.comments.first().map(|c| c.status.clone());
    assert_eq!(status(h.state()).as_deref(), Some("open"));
    h.state_mut()
        .apply(&ctx, UiCmd::CommentSet(Some(0), comment, true), area);
    wait_until(&mut h, "comentario resuelto", |a| {
        status(a).as_deref() == Some("resolved")
    });
    h.state_mut()
        .apply(&ctx, UiCmd::CommentSet(Some(0), comment, false), area);
    wait_until(&mut h, "comentario reabierto", |a| {
        status(a).as_deref() == Some("open")
    });
    h.state_mut()
        .apply(&ctx, UiCmd::CommentDelete(Some(0), comment), area);
    wait_until(&mut h, "comentario borrado", |a| {
        ws(a).ideas.comments.is_empty()
    });
}

/// «Corregir»: el agente elegido recibe los comentarios abiertos de la fase para comprobarlos
/// y corregirlos; lo ya resuelto no se le pide otra vez.
#[test]
fn fixing_a_phase_sends_only_its_open_comments_to_the_chosen_agent() {
    use forge_core::ideas::{NewComment, Phase};
    let _serial = serial();
    let dir = project("fix-phase");
    with_branch(&dir, "feat/webhook");
    let echo = if cfg!(windows) { "Write-Host" } else { "echo" };
    std::fs::write(
        dir.join(".forge/agents.toml"),
        format!(
            "[[agents]]\nid = \"fake\"\nname = \"Agente de prueba\"\ncommand = \"{echo} corrige:\"\n"
        ),
    )
    .unwrap();
    let mut h = app(dir);
    wait_until(&mut h, "shell listo", |a| {
        ws(a).is_quiet(Duration::from_millis(500))
    });
    let path = ws(h.state()).project.path.clone();
    let mut phase = Phase::new("Webhook");
    phase.branch = Some("feat/webhook".into());
    let plan = h
        .state_mut()
        .db(|s| s.add_plan(Some(&path), "Recibos", "", &[phase], "claude-code"))
        .unwrap();
    for (text, resolved) in [("zzabierto", false), ("zzresuelto", true)] {
        let id = h
            .state_mut()
            .db(|s| {
                s.add_review_comment(
                    Some(&path),
                    plan,
                    0,
                    NewComment {
                        text,
                        file: None,
                        line: None,
                    },
                    "codex",
                )
            })
            .unwrap();
        if resolved {
            h.state_mut()
                .db(|s| s.resolve_review_comment(Some(&path), id, true, "ya"))
                .unwrap();
        }
    }
    ws_mut(h.state_mut()).ideas.dirty = true;
    wait_until(&mut h, "comentarios cargados", |a| {
        ws(a).ideas.comments.len() == 2 && !ws(a).ideas.items.is_empty()
    });
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    h.state_mut()
        .apply(&ctx, UiCmd::FixPhase(plan, 0, "fake".into()), area);
    // Lo que imprime el agente (no el eco del comando, que lleva una comilla tras «corrige:»),
    // sin los saltos que mete el ancho de la terminal al partir las líneas largas.
    let said = |a: &App| {
        let text = ws(a).shell_text().replace('\n', "");
        text.rfind("corrige: A reviewer")
            .map(|at| text[at..].to_string())
    };
    // Si no llega, se enseña qué hay en la pantalla (en Windows es lo que importa ver).
    let start = Instant::now();
    while !(ws(h.state()).panel_count() == 2
        && said(h.state()).is_some_and(|s| s.contains("review_comment_resolve")))
    {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "tiempo agotado: el agente recibe los comentarios\n{}",
            timed_out(h.state(), 0, Duration::ZERO)
        );
        h.run_steps(2);
        std::thread::sleep(Duration::from_millis(50));
    }
    let said = said(h.state()).unwrap();
    let screen = ws(h.state()).shell_text();
    assert!(
        said.contains("zzabierto"),
        "se le manda el abierto: {said}\n--- pantalla ---\n{screen}"
    );
    assert!(
        !said.contains("zzresuelto"),
        "no el ya resuelto: {said}\n--- pantalla ---\n{screen}"
    );
    // Plan #238: el agente sabe dónde está el repositorio, sea cual sea su carpeta. Write-Host
    // (Windows) enseña tal cual el escape de los argumentos nativos (\"): se deshace al comparar.
    assert!(
        said.replace("\\\"", "\"")
            .contains(&format!("git -C \"{}\"", path.display())),
        "con la ruta del repositorio: {said}\n--- pantalla ---\n{screen}"
    );
}

/// «Aprender»: de los comentarios resueltos se propone qué recordar; solo se guarda en la
/// memoria lo que la persona marca, y nada se propone dos veces.
#[test]
fn only_the_lessons_the_owner_ticks_reach_the_memory_and_none_is_proposed_twice() {
    use forge_core::ideas::{NewComment, Phase};
    let _serial = serial();
    let dir = project("learn");
    let mut h = app(dir);
    let path = ws(h.state()).project.path.clone();
    let plan = h
        .state_mut()
        .db(|s| {
            s.add_plan(
                Some(&path),
                "Recibos",
                "",
                &[Phase::new("Webhook")],
                "claude-code",
            )
        })
        .unwrap();
    for text in ["Sin tiempo de espera en la llamada", "Nombre confuso"] {
        let id = h
            .state_mut()
            .db(|s| {
                s.add_review_comment(
                    Some(&path),
                    plan,
                    0,
                    NewComment {
                        text,
                        file: None,
                        line: None,
                    },
                    "codex",
                )
            })
            .unwrap();
        h.state_mut()
            .db(|s| s.resolve_review_comment(Some(&path), id, true, "arreglado"))
            .unwrap();
    }
    ws_mut(h.state_mut()).ideas.dirty = true;
    wait_until(&mut h, "comentarios cargados", |a| {
        ws(a).ideas.comments.len() == 2 && !ws(a).ideas.items.is_empty()
    });
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    h.state_mut()
        .apply(&ctx, UiCmd::LearnOpen(Some(0), plan, 0), area);
    let learning = ws(h.state()).ideas.learning.first().expect("propuestas");
    assert_eq!(learning.items.len(), 2);
    assert!(
        learning.items.iter().all(|i| !i.save),
        "nada marcado de salida"
    );
    // Se marca solo la primera y se guarda: la segunda se da por vista.
    ws_mut(h.state_mut()).ideas.learning[0].items[0].save = true;
    let phase_id = ws(h.state()).ideas.learning[0].phase_id.clone();
    h.state_mut()
        .apply(&ctx, UiCmd::LearnSave(Some(0), plan, phase_id), area);
    assert!(ws(h.state()).ideas.learning.is_empty());
    let found = h
        .state_mut()
        .db(|s| s.search_memories(&path, "espera", Some("error"), 10))
        .unwrap();
    assert_eq!(found.len(), 1, "lo marcado está en la memoria");
    assert!(
        h.state_mut()
            .db(|s| s.search_memories(&path, "confuso", None, 10))
            .unwrap()
            .is_empty(),
        "lo no marcado, no"
    );
    ws_mut(h.state_mut()).ideas.dirty = true;
    wait_until(&mut h, "comentarios vistos", |a| {
        ws(a).ideas.comments.iter().all(|c| c.learned)
    });
    h.state_mut()
        .apply(&ctx, UiCmd::LearnOpen(Some(0), plan, 0), area);
    assert!(
        ws(h.state()).ideas.learning.is_empty(),
        "no se propone dos veces"
    );
}

/// Con varias fases abiertas en «Aprender», cada una conserva su lista y sus casillas: abrir
/// otra no cierra ni desmarca la anterior, y guardar una deja la otra como estaba.
#[test]
fn learn_lists_of_two_phases_stay_open_side_by_side() {
    use forge_core::ideas::{NewComment, Phase};
    let _serial = serial();
    let dir = project("learn-two");
    let mut h = app(dir);
    let path = ws(h.state()).project.path.clone();
    let plan = h
        .state_mut()
        .db(|s| {
            s.add_plan(
                Some(&path),
                "Recibos",
                "",
                &[Phase::new("Webhook"), Phase::new("Cobro")],
                "claude-code",
            )
        })
        .unwrap();
    for phase in 0..2 {
        let id = h
            .state_mut()
            .db(|s| {
                s.add_review_comment(
                    Some(&path),
                    plan,
                    phase,
                    NewComment {
                        text: "Falta el tiempo de espera",
                        file: None,
                        line: None,
                    },
                    "codex",
                )
            })
            .unwrap();
        h.state_mut()
            .db(|s| s.resolve_review_comment(Some(&path), id, true, "ya"))
            .unwrap();
    }
    ws_mut(h.state_mut()).ideas.dirty = true;
    wait_until(&mut h, "comentarios cargados", |a| {
        ws(a).ideas.comments.len() == 2 && ws(a).ideas.items.iter().any(|i| i.phases.len() == 2)
    });
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    h.state_mut()
        .apply(&ctx, UiCmd::LearnOpen(Some(0), plan, 0), area);
    ws_mut(h.state_mut()).ideas.learning[0].items[0].save = true;
    h.state_mut()
        .apply(&ctx, UiCmd::LearnOpen(Some(0), plan, 1), area);
    let lists = &ws(h.state()).ideas.learning;
    assert_eq!(lists.len(), 2, "las dos listas siguen abiertas");
    assert!(
        lists[0].items[0].save,
        "lo marcado en la primera se conserva"
    );
    // Guardar la primera no toca la segunda.
    let first = lists[0].phase_id.clone();
    h.state_mut()
        .apply(&ctx, UiCmd::LearnSave(Some(0), plan, first), area);
    let lists = &ws(h.state()).ideas.learning;
    assert_eq!(lists.len(), 1);
    assert_eq!(lists[0].phase_id, ws(h.state()).ideas.items[0].phases[1].id);
}

/// «Revisar» anota la revisión (agente y hora de inicio) y el panel de planes la recibe, para
/// poder mostrar cuánto lleva y cuánto falta.
#[test]
fn starting_a_review_records_it_so_the_phase_can_show_its_progress() {
    use forge_core::ideas::Phase;
    let _serial = serial();
    let dir = project("review-run");
    with_branch(&dir, "feat/webhook");
    let echo = if cfg!(windows) { "Write-Host" } else { "echo" };
    std::fs::write(
        dir.join(".forge/agents.toml"),
        format!(
            "[[agents]]\nid = \"fake\"\nname = \"Agente de prueba\"\ncommand = \"{echo} revisa:\"\n"
        ),
    )
    .unwrap();
    let mut h = app(dir);
    wait_until(&mut h, "shell listo", |a| {
        ws(a).is_quiet(Duration::from_millis(500))
    });
    let path = ws(h.state()).project.path.clone();
    let mut phase = Phase::new("Webhook");
    phase.branch = Some("feat/webhook".into());
    let plan = h
        .state_mut()
        .db(|s| s.add_plan(Some(&path), "Recibos", "", &[phase], "claude-code"))
        .unwrap();
    ws_mut(h.state_mut()).ideas.dirty = true;
    wait_until(&mut h, "plan cargado", |a| !ws(a).ideas.items.is_empty());
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    h.state_mut()
        .apply(&ctx, UiCmd::ReviewPhase(plan, 0, "fake".into()), area);
    wait_until(&mut h, "la revisión llega al panel", |a| {
        ws(a)
            .ideas
            .runs
            .iter()
            .any(|r| r.agent == "fake" && r.ended_at.is_none())
    });
    wait_until(&mut h, "el revisor se abre", |a| ws(a).panel_count() == 2);
}

/// Plan #238: un proyecto con un plan cuya fase tiene rama y un comentario abierto, listo para
/// «Revisar» y «Corregir». `git` dice si la carpeta es un repositorio; `branch`, si la rama de
/// la fase existe en él.
fn review_preflight_case(name: &str, git: bool, branch: bool) -> (Harness<'static, App>, i64) {
    use forge_core::ideas::{NewComment, Phase};
    let dir = project(name);
    if branch {
        with_branch(&dir, "feat/cuentas");
    }
    if !git {
        std::fs::remove_dir_all(dir.join(".git")).unwrap();
    }
    let echo = if cfg!(windows) { "Write-Host" } else { "echo" };
    std::fs::write(
        dir.join(".forge/agents.toml"),
        format!(
            "[[agents]]\nid = \"fake\"\nname = \"Agente de prueba\"\ncommand = \"{echo} revisa:\"\n"
        ),
    )
    .unwrap();
    let mut h = app(dir);
    wait_until(&mut h, "shell listo", |a| {
        ws(a).is_quiet(Duration::from_millis(500))
    });
    let path = ws(h.state()).project.path.clone();
    let mut phase = Phase::new("Módulos de cuentas");
    phase.branch = Some("feat/cuentas".into());
    let plan = h
        .state_mut()
        .db(|s| s.add_plan(Some(&path), "Facturación", "", &[phase], "claude-code"))
        .unwrap();
    let comment = NewComment {
        text: "zzabierto",
        file: None,
        line: None,
    };
    h.state_mut()
        .db(|s| s.add_review_comment(Some(&path), plan, 0, comment, "codex"))
        .unwrap();
    ws_mut(h.state_mut()).ideas.dirty = true;
    wait_until(&mut h, "plan y comentario cargados", |a| {
        !ws(a).ideas.items.is_empty() && !ws(a).ideas.comments.is_empty()
    });
    (h, plan)
}

/// Pulsa «Revisar» y luego «Corregir»: ninguno abre al agente; devuelve el aviso de cada uno.
fn review_and_fix_are_refused(h: &mut Harness<'static, App>, plan: i64) -> Vec<String> {
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    let mut errors = Vec::new();
    for cmd in [
        UiCmd::ReviewPhase(plan, 0, "fake".into()),
        UiCmd::FixPhase(plan, 0, "fake".into()),
    ] {
        h.state_mut().apply(&ctx, cmd, area);
        h.run_steps(5);
        assert_eq!(ws(h.state()).panel_count(), 1, "no se abre ningún agente");
        errors.push(h.state_mut().error.take().unwrap_or_default());
    }
    ws_mut(h.state_mut()).ideas.dirty = true;
    wait_until(h, "se relee", |a| !ws(a).ideas.dirty);
    assert!(ws(h.state()).ideas.runs.is_empty(), "no se anota revisión");
    errors
}

/// El caso real del plan #238: «Revisar con Codex» en un proyecto cuya carpeta no es un
/// repositorio git. Forge no abre al agente (no podría leer el diff) y dice por qué.
#[test]
fn reviewing_a_phase_outside_a_git_repository_is_refused_with_a_reason() {
    let _serial = serial();
    let (mut h, plan) = review_preflight_case("review-no-git", false, false);
    for error in review_and_fix_are_refused(&mut h, plan) {
        assert!(
            error.contains(forge_core::git::not_a_repo()),
            "el aviso dice que no es un repositorio: {error:?}"
        );
    }
}

/// La rama de la fase vive en otro proyecto: Forge no abre al agente y nombra la rama.
#[test]
fn reviewing_a_phase_whose_branch_is_not_here_is_refused_with_a_reason() {
    let _serial = serial();
    let (mut h, plan) = review_preflight_case("review-no-branch", true, false);
    for error in review_and_fix_are_refused(&mut h, plan) {
        assert!(
            error.contains("feat/cuentas"),
            "el aviso nombra la rama: {error:?}"
        );
    }
}

/// Con la rama en el repositorio, «Revisar» abre al revisor como siempre.
#[test]
fn reviewing_a_phase_whose_branch_exists_opens_the_reviewer() {
    let _serial = serial();
    let (mut h, plan) = review_preflight_case("review-branch-ok", true, true);
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    h.state_mut()
        .apply(&ctx, UiCmd::ReviewPhase(plan, 0, "fake".into()), area);
    wait_until(&mut h, "el revisor se abre", |a| ws(a).panel_count() == 2);
    assert!(h.state().error.is_none());
}

/// Una fase lista para revisar muestra «Revisar» aunque Forge no encuentre ningún agente: el
/// botón no desaparece sin explicación (avisa y vuelve a buscarlos al pulsarlo).
#[test]
fn the_review_button_stays_when_no_agent_is_found() {
    use forge_core::ideas::Phase;
    let _serial = serial();
    let mut h = app(project("review-no-agents"));
    let path = ws(h.state()).project.path.clone();
    let mut phase = Phase::new("Webhook");
    phase.branch = Some("feat/webhook".into());
    phase.status = "doing".into();
    h.state_mut()
        .db(|s| s.add_plan(Some(&path), "Recibos", "", &[phase], "claude-code"))
        .unwrap();
    // Ningún agente activo: la lista de revisores queda vacía.
    for a in ws_mut(h.state_mut()).project.agents.iter_mut() {
        a.enabled = false;
    }
    ws_mut(h.state_mut()).ideas.dirty = true;
    ws_mut(h.state_mut()).ideas.open = true;
    wait_until(&mut h, "plan cargado", |a| !ws(a).ideas.items.is_empty());
    h.run_steps(3);
    assert!(ws(h.state()).ideas.reviewers.is_empty());
    assert!(
        h.query_by_label_contains("Revisar").is_some(),
        "el botón sigue ahí"
    );
}

/// Una fase lista para revisar dice qué revisor le toca y por qué (plan #84): la hizo Claude
/// Code y hay Codex instalado, así que la revisaría Codex, de otra empresa. Solo texto: no se
/// abre nada.
#[test]
fn a_reviewable_phase_names_its_reviewer_from_another_company() {
    use forge_core::ideas::Phase;
    let _serial = serial();
    let mut h = app(project("cross-reviewer"));
    // Instalados (simulados) tras la detección de fondo, que si no los pisa.
    wait_until(&mut h, "detección de agentes", |a| {
        !a.detecting.load(std::sync::atomic::Ordering::SeqCst)
    });
    for program in ["claude", "codex"] {
        h.state().agents.lock().unwrap().insert(
            program.into(),
            forge_core::agents::Detection {
                path: Some(format!("/bin/{program}").into()),
                version: None,
            },
        );
    }
    let path = ws(h.state()).project.path.clone();
    let mut phase = Phase::new("Webhook");
    phase.branch = Some("feat/webhook".into());
    phase.status = "doing".into();
    // Quien la marcó en curso, como lo guarda el MCP («claude-code»).
    phase.worked_by = Some("claude-code".into());
    h.state_mut()
        .db(|s| s.add_plan(Some(&path), "Recibos", "", &[phase], "claude-code"))
        .unwrap();
    ws_mut(h.state_mut()).ideas.dirty = true;
    ws_mut(h.state_mut()).ideas.open = true;
    wait_until(&mut h, "plan cargado", |a| !ws(a).ideas.items.is_empty());
    h.run_steps(3);
    assert!(
        h.query_by_label_contains("Revisor: Codex (otra empresa que Claude Code)")
            .is_some(),
        "la fase dice qué revisor le toca y por qué"
    );
    assert_eq!(ws(h.state()).panel_count(), 1, "no se abre ningún revisor");
}

/// Pedirle algo a un agente nunca escribe en la terminal de su revisión (es de solo lectura y
/// está revisando otra cosa): abre una propia.
#[test]
fn asking_an_agent_never_types_into_its_read_only_review_terminal() {
    let _serial = serial();
    let dir = project("review-not-typed");
    let echo = if cfg!(windows) { "Write-Host" } else { "echo" };
    std::fs::write(
        dir.join(".forge/agents.toml"),
        format!(
            "[[agents]]\nid = \"fake\"\nname = \"Agente de prueba\"\ncommand = \"{echo} pedido:\"\n"
        ),
    )
    .unwrap();
    let mut h = app(dir);
    wait_until(&mut h, "shell listo", |a| {
        ws(a).is_quiet(Duration::from_millis(500))
    });
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    // Solo existe el revisor del agente (enfocado): la petición no entra en él.
    h.state_mut().workspaces[0].review_agent(&ctx, "fake", "revisa", area);
    wait_until(&mut h, "el revisor está abierto", |a| {
        ws(a).panel_count() == 2 && ws(a).shell_text().contains("pedido: revisa")
    });
    h.state_mut().workspaces[0].ask_agent(&ctx, "fake", "corrige", area);
    wait_until(&mut h, "la petición abre su propio panel", |a| {
        ws(a).panel_count() == 3 && ws(a).shell_text().contains("pedido: corrige")
    });
}

/// Una división se gira desde la cabecera del panel: lado a lado ↔ uno encima del otro.
#[test]
fn a_split_can_be_rotated_from_the_panel_header() {
    use crate::layout::Dir;
    let _serial = serial();
    let mut h = app(project("rotate"));
    h.run_steps(3);
    h.key_press_modifiers(CMD, Key::D);
    h.run_steps(3);
    assert_eq!(
        ws(h.state()).focused_split(),
        Some(Dir::Row),
        "⌘D: lado a lado"
    );
    // Cada panel tiene el botón; el del enfocado (el nuevo) basta.
    let rotate = h.get_all_by_label("Poner uno encima del otro").count();
    assert_eq!(rotate, 2, "un botón por panel de la división");
    h.get_all_by_label("Poner uno encima del otro")
        .next()
        .unwrap()
        .click();
    h.run_steps(3);
    assert_eq!(ws(h.state()).focused_split(), Some(Dir::Column));
    h.get_all_by_label("Poner lado a lado")
        .next()
        .unwrap()
        .click();
    h.run_steps(3);
    assert_eq!(ws(h.state()).focused_split(), Some(Dir::Row));
}

/// Elegir con ↑↓ y pulsar Enter acepta la sugerencia elegida (no ejecuta lo escrito).
#[test]
#[cfg_attr(
    windows,
    ignore = "folder suggestions while typing come from Forge's zsh (OSC 7777)"
)]
fn enter_accepts_the_suggestion_chosen_with_the_arrows() {
    let _serial = serial();
    let dir = project("suggest-enter");
    std::fs::create_dir_all(dir.join("Programar")).unwrap();
    std::fs::create_dir_all(dir.join("proyectos")).unwrap();
    let mut h = app(dir.clone());
    wait_until(&mut h, "shell listo", |a| {
        ws(a).is_quiet(Duration::from_millis(500))
    });
    let osc = format!("printf '\\e]7777;cd pro\\x1f{}\\a'", dir.display());
    h.event(egui::Event::Text(osc));
    h.key_press(Key::Enter);
    for _ in 0..40 {
        h.run_steps(2);
        if h.query_by_label("proyectos/").is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    h.get_by_label("Programar/");
    h.key_press(Key::ArrowDown);
    h.run_steps(2);
    h.key_press(Key::Enter);
    // "pro" ya está escrito: solo se envía lo que falta (aquí la línea real no tiene "cd
    // pro" porque el aviso lo simula printf).
    wait_until(&mut h, "Enter escribe la elegida", |a| {
        ws(a).shell_text().contains("yectos/")
    });
    assert!(
        h.query_by_label("proyectos/").is_none(),
        "la lista se cierra"
    );
}

/// Terminales tipo VS Code: ⌘T y el + añaden al mismo panel, la lista lateral cambia de
/// una a otra, ⌘⇧] pasa a la siguiente y la papelera cierra una.
#[test]
fn stacked_terminals_from_the_panel_ui() {
    let _serial = serial();
    let mut h = app(project("tabs-ui"));
    h.run_steps(3);
    let first = ws(h.state()).focused();
    // ⌘T y el + de la cabecera: terminales nuevas en el mismo panel.
    h.key_press_modifiers(CMD, Key::T);
    h.run_steps(3);
    h.get_all_by_label(forge_core::tr!("Nueva terminal en este panel (⌘T)"))
        .next()
        .unwrap()
        .click();
    h.run_steps(3);
    assert_eq!(ws(h.state()).panel_count(), 3);
    let tabs = ws(h.state()).panel_tabs(first);
    assert_eq!(tabs.len(), 3, "las tres en el mismo panel");

    // Lista lateral: clic en la primera fila la pone a la vista.
    h.get_by_label_contains("Terminal 1 de 3").click();
    h.run_steps(3);
    assert_eq!(ws(h.state()).focused(), first, "la primera fila");

    // ⌘⇧]: la siguiente.
    h.key_press_modifiers(CMD_SHIFT, Key::CloseBracket);
    h.run_steps(3);
    assert_eq!(ws(h.state()).focused(), tabs[1]);

    // Papelera de una fila: cierra esa terminal.
    let trash = |h: &Harness<'_, App>| {
        h.get_all_by(|n| n.label().is_some_and(|l| l.starts_with("Cerrar «")))
            .count()
    };
    assert_eq!(trash(&h), 3, "una papelera por fila");
    h.get_all_by(|n| n.label().is_some_and(|l| l.starts_with("Cerrar «")))
        .next()
        .unwrap()
        .click();
    h.run_steps(3);
    assert_eq!(ws(h.state()).panel_count(), 2);
}

/// Una terminal que escribe mientras está oculta lleva aviso en la lista; las filas se
/// reordenan arrastrándolas.
#[test]
fn hidden_terminals_show_activity_and_rows_reorder_by_drag() {
    let _serial = serial();
    let mut h = app(project("tabs-polish"));
    wait_until(&mut h, "shell listo", |a| {
        ws(a).is_quiet(Duration::from_millis(500))
    });
    let first = ws(h.state()).focused();
    // Escribe dentro de un segundo; mientras, se pasa a otra terminal del panel.
    h.event(egui::Event::Text("sleep 1; echo zzoculta".into()));
    h.key_press(Key::Enter);
    h.run_steps(2);
    h.key_press_modifiers(CMD, Key::T);
    h.run_steps(3);
    let second = ws(h.state()).focused();
    assert_ne!(first, second);
    wait_until(&mut h, "aviso de la terminal oculta", |a| {
        ws(a).has_tab_alert(first)
    });
    assert!(
        !ws(h.state()).has_tab_alert(second),
        "la visible no lleva aviso"
    );

    // Arrastrar la segunda fila por encima de la primera.
    h.key_press_modifiers(CMD, Key::T);
    h.run_steps(3);
    let tabs = ws(h.state()).panel_tabs(first);
    assert_eq!(tabs.len(), 3);
    let row = |h: &Harness<'_, App>, n: usize| {
        h.get_by_label_contains(&format!("Terminal {n} de 3"))
            .rect()
            .center()
    };
    let (from, to) = (row(&h, 3), row(&h, 1));
    let button = |pos, pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    };
    h.event(egui::Event::PointerMoved(from));
    h.event(button(from, true));
    h.run_steps(2);
    for k in 1..=6 {
        let y = from.y + (to.y - 10.0 - from.y) * k as f32 / 6.0;
        h.event(egui::Event::PointerMoved(egui::pos2(from.x, y)));
        h.run_steps(1);
    }
    h.event(button(egui::pos2(from.x, to.y - 10.0), false));
    h.run_steps(3);
    assert_eq!(
        ws(h.state()).panel_tabs(first),
        vec![tabs[2], tabs[0], tabs[1]],
        "la tercera pasa a la primera posición"
    );
}

#[test]
fn projects_reorder_by_dragging_their_icon() {
    let _serial = serial();
    let (a, b, c) = (project("drag-a"), project("drag-b"), project("drag-c"));
    let store = Store::in_memory().unwrap();
    for p in [&a, &b, &c] {
        store
            .touch(p, p.file_name().unwrap().to_str().unwrap())
            .unwrap();
    }
    store.set_setting("active", &a.to_string_lossy()).unwrap();
    let mut h = app_with(store, None);
    h.run_steps(3);
    let name = |p: &PathBuf| p.file_name().unwrap().to_str().unwrap().to_string();
    let rect = |h: &Harness<'_, App>, p: &PathBuf| h.get_by_label(&name(p)).rect();
    // Se agarra por el icono de carpeta y se suelta encima del primero.
    let from = egui::pos2(rect(&h, &c).min.x + 14.0, rect(&h, &c).center().y);
    let to = egui::pos2(from.x, rect(&h, &a).min.y + 4.0);
    let button = |pos, pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    };
    h.event(egui::Event::PointerMoved(from));
    h.event(button(from, true));
    h.run_steps(2);
    for k in 1..=6 {
        let y = from.y + (to.y - from.y) * k as f32 / 6.0;
        h.event(egui::Event::PointerMoved(egui::pos2(from.x, y)));
        h.run_steps(1);
    }
    h.event(button(to, false));
    h.run_steps(3);
    let order: Vec<_> = h
        .state()
        .workspaces
        .iter()
        .map(|w| w.project.path.clone())
        .collect();
    assert_eq!(
        order,
        vec![c.clone(), a.clone(), b.clone()],
        "C pasa arriba"
    );
    assert_eq!(h.state().active, Some(1), "sigue activo A");
    // Y el orden queda guardado para la próxima vez.
    let saved = h.state().store.as_ref().unwrap().open_projects().unwrap();
    assert_eq!(saved, order);
}

#[test]
fn the_app_closes_phases_whose_branch_reached_main() {
    let _serial = serial();
    let dir = project("merged-app");
    let ok = std::process::Command::new("sh")
        .args([
            "-c",
            "git commit -qm inicio && git switch -qc feat/uno && echo 2 > b.txt && git add -A \
             && git commit -qm uno && git switch -q main && git merge -q --squash feat/uno \
             && git commit -qm 'uno (#1)'",
        ])
        .current_dir(&dir)
        .status()
        .unwrap()
        .success();
    assert!(ok);
    // Base en archivo: la comprobación corre en otro hilo con su propia conexión.
    let db = dir.join(".forge/test.db");
    let store = Store::open(&db).unwrap();
    let id = store
        .add_idea(Some(&dir), "Plan", "", "claude-code")
        .unwrap();
    let phase = forge_core::ideas::Phase {
        title: "Uno".into(),
        notes: String::new(),
        status: "doing".into(),
        branch: Some("feat/uno".into()),
        tasks: Vec::new(),
        ..Default::default()
    };
    store
        .set_phases(Some(&dir), id, &[phase], "claude-code")
        .unwrap();
    let mut h = app_with(store, Some(dir.clone()));
    h.run_steps(3);
    h.state_mut().merged_check = Instant::now() - Duration::from_secs(600);
    wait_until(&mut h, "la fase se cierra sola", |a| {
        a.store
            .as_ref()
            .unwrap()
            .get_idea(Some(&dir), id)
            .unwrap()
            .unwrap()
            .status
            == "done"
    });
}

#[test]
fn opened_projects_keep_a_plain_path() {
    // En Windows, `canonicalize` antepone `\\?\`: PowerShell lo mostraba en el prompt
    // (`Microsoft.PowerShell.Core\FileSystem::\\?\C:\…`) y llegaba así al MCP.
    let _serial = serial();
    let h = app(project("plain-path"));
    let path = ws(h.state()).project.path.to_string_lossy().into_owned();
    assert!(!path.starts_with(r"\\?\"), "{path}");
    let server = ws(h.state()).mcp_server().unwrap();
    assert!(!server.command.starts_with(r"\\?\"), "{}", server.command);
}

#[test]
fn composed_text_reaches_the_shell() {
    // Teclas muertas (´ + a = á) y métodos de entrada: macOS entrega el texto compuesto
    // como Ime::Commit, solo si quien tiene el foco lo pidió.
    let _serial = serial();
    let mut h = app(project("ime"));
    wait_until(&mut h, "shell listo", |a| {
        ws(a).is_quiet(Duration::from_millis(500))
    });
    assert!(
        h.output().platform_output.ime.is_some(),
        "la terminal pide el IME"
    );
    h.event(egui::Event::Text("echo zz".into()));
    h.event(egui::Event::Ime(egui::ImeEvent::Commit("áñ@".into())));
    h.key_press(Key::Enter);
    wait_until(&mut h, "el shell recibe lo compuesto", |a| {
        ws(a).shell_text().matches("zzáñ@").count() >= 2
    });
}

#[test]
fn the_close_button_hides_forge_on_macos_instead_of_quitting() {
    // La X roja cortaba agentes y procesos en marcha: en macOS esconde Forge (como ⌘H) y
    // ⌘Q sale. Los cierres que pide Forge (reiniciar tras actualizar) sí cierran.
    let _serial = serial();
    let mut h = app(project("close-hides"));
    let close = |h: &mut Harness<'_, App>| {
        h.input_mut()
            .viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .events
            .push(egui::ViewportEvent::Close);
        h.run_steps(1);
        h.output().viewport_output[&egui::ViewportId::ROOT]
            .commands
            .contains(&egui::ViewportCommand::CancelClose)
    };
    assert_eq!(close(&mut h), cfg!(target_os = "macos"));
    h.state_mut().quitting = true;
    assert!(!close(&mut h), "Forge pidió cerrar: se cierra");
}

#[test]
fn the_compact_offer_types_slash_compact_or_waits_for_later() {
    // Con mucho contexto, el mod de Claude Code avisa y el panel ofrece compactar.
    let _serial = serial();
    let mut h = app(project("compact"));
    wait_until(&mut h, "shell listo", |a| {
        ws(a).is_quiet(Duration::from_millis(500))
    });
    let panel = ws(h.state()).focused();
    h.state_mut().workspaces[0].compact_offer(panel);
    // Mientras la terminal escribe, el botón espera (no corta la respuesta del agente).
    h.event(egui::Event::Text("echo ocupado".into()));
    h.key_press(Key::Enter);
    h.run_steps(3);
    use egui_kittest::kittest::NodeT;
    assert!(
        h.get_by_label("Compactar").accesskit_node().is_disabled(),
        "con la terminal escribiendo, el botón espera"
    );
    wait_until(&mut h, "terminal tranquila", |a| {
        ws(a).is_quiet(Duration::from_millis(2200))
    });
    h.run_steps(3);
    h.get_by_label("Compactar").click();
    wait_until(&mut h, "la terminal recibe /compact", |a| {
        ws(a).shell_text().contains("/compact")
    });
    h.run_steps(2);
    assert!(h.query_by_label("Compactar").is_none(), "la franja se va");
    // «Luego»: se va sin escribir nada (el mod vuelve a ofrecerlo más adelante).
    h.state_mut().workspaces[0].compact_offer(panel);
    h.run_steps(3);
    h.get_by_label("Luego").click();
    h.run_steps(3);
    assert!(h.query_by_label("Compactar").is_none());
}

#[test]
fn clicking_an_agent_goes_to_its_open_terminal_instead_of_opening_another() {
    let _serial = serial();
    let dir = project("agent-click");
    std::fs::write(
        dir.join(".forge/agents.toml"),
        "[[agents]]\nid = \"fake\"\nname = \"Agente de prueba\"\ncommand = \"sleep 60\"\n",
    )
    .unwrap();
    let mut h = app(dir);
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    let before = ws(h.state()).panel_count();
    let root = ws(h.state()).focused();
    let click = |h: &mut Harness<'_, App>, new: bool| {
        h.state_mut()
            .apply(&ctx, UiCmd::AgentClick("fake".into(), new), area);
        h.run_steps(2);
    };
    click(&mut h, false);
    assert_eq!(ws(h.state()).panel_count(), before + 1, "abre el agente");
    let agent = ws(h.state()).agent_panels("fake")[0];
    h.state_mut().apply(&ctx, UiCmd::GoToPanel(root), area);
    assert_eq!(ws(h.state()).focused(), root);
    click(&mut h, false);
    assert_eq!(ws(h.state()).panel_count(), before + 1, "no abre otro");
    assert_eq!(ws(h.state()).focused(), agent, "lleva a su terminal");
    click(&mut h, true);
    assert_eq!(
        ws(h.state()).panel_count(),
        before + 2,
        "+ abre una sesión nueva"
    );
    assert_eq!(ws(h.state()).agent_panels("fake").len(), 2);
}

#[test]
fn a_thread_marked_unread_stays_so_until_you_go_back_to_it() {
    let _serial = serial();
    let dir = project("unread");
    std::fs::write(
        dir.join(".forge/agents.toml"),
        "[[agents]]\nid = \"fake\"\nname = \"Agente de prueba\"\ncommand = \"sleep 60\"\n",
    )
    .unwrap();
    let mut h = app(dir);
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    h.state_mut()
        .apply(&ctx, UiCmd::AgentClick("fake".into(), false), area);
    let agent = ws(h.state()).agent_panels("fake")[0];
    h.state_mut().apply(&ctx, UiCmd::ToggleUnread(agent), area);
    assert!(ws(h.state()).unread.contains(&agent));
    h.state_mut().apply(&ctx, UiCmd::ToggleUnread(agent), area);
    assert!(ws(h.state()).unread.is_empty(), "otro clic lo desmarca");
    h.state_mut().apply(&ctx, UiCmd::ToggleUnread(agent), area);
    h.state_mut().apply(&ctx, UiCmd::GoToPanel(agent), area);
    assert!(
        ws(h.state()).unread.is_empty(),
        "al volver a él queda leído"
    );
    // Un hilo que ya no existe no deja el aviso colgado en el proyecto.
    h.state_mut().apply(&ctx, UiCmd::ToggleUnread(9999), area);
    assert!(!ws(h.state()).has_unread());
    h.state_mut().apply(&ctx, UiCmd::ToggleUnread(agent), area);
    assert!(ws(h.state()).has_unread());
}

#[test]
fn diff_comments_go_to_the_focused_agent_and_are_cleared() {
    let _serial = serial();
    let dir = project("diff-comments");
    std::fs::write(
        dir.join(".forge/agents.toml"),
        "[[agents]]\nid = \"fake\"\nname = \"Agente de prueba\"\ncommand = \"sleep 60\"\n",
    )
    .unwrap();
    let mut h = app(dir);
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    h.state_mut()
        .apply(&ctx, UiCmd::AgentClick("fake".into(), false), area);
    let agent = ws(h.state()).agent_panels("fake")[0];
    h.state_mut()
        .apply(&ctx, UiCmd::FilesOpen("main.ts".into()), area);
    h.state_mut()
        .apply(&ctx, UiCmd::FilesMode(files_panel::ViewMode::Diff), area);
    let viewer = h.state_mut().workspaces[0].files.viewer.as_mut().unwrap();
    viewer
        .comments
        .push((3, "+let x = 1;".into(), "rename x".into()));
    h.state_mut().apply(&ctx, UiCmd::FilesSendComments, area);
    let ws = ws(h.state());
    assert!(ws.files.viewer.as_ref().unwrap().comments.is_empty());
    assert_eq!(
        ws.focused(),
        agent,
        "lleva al agente que recibe los comentarios"
    );
}

#[test]
fn closing_the_last_terminal_keeps_the_project_open() {
    let _serial = serial();
    let mut h = app(project("close-last"));
    assert_eq!(ws(h.state()).panel_count(), 1);
    h.key_press_modifiers(CMD, Key::W);
    h.run_steps(5);
    assert_eq!(h.state().workspaces.len(), 1, "el proyecto sigue abierto");
    assert_eq!(ws(h.state()).panel_count(), 1, "con una terminal nueva");
}

#[test]
fn cmd_j_hides_and_shows_the_terminals_under_an_open_file() {
    let _serial = serial();
    let mut h = app(project("hide-terminal"));
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    h.state_mut()
        .apply(&ctx, UiCmd::FilesOpen("main.ts".into()), area);
    h.run_steps(3);
    assert!(!ws(h.state()).files.terminal_hidden);
    h.key_press_modifiers(CMD, Key::J);
    h.run_steps(3);
    assert!(
        ws(h.state()).files.terminal_hidden,
        "⌘J esconde las terminales"
    );
    h.get_by_label_contains("Mostrar terminal").click();
    h.run_steps(3);
    assert!(
        !ws(h.state()).files.terminal_hidden,
        "la barra las vuelve a mostrar"
    );
}

/// Informe: cambiar el nombre de una cuenta nueva colgaba el Mac. Escribir en el campo y
/// guardarlo con Enter tiene que ser instantáneo y no crear nada en disco.
/// Un modelo por API se añade desde Ajustes: se elige el proveedor, se pega la clave (campo
/// oculto) y la cuenta aparece. La clave va al llavero y no se vuelve a mostrar.
#[test]
fn model_and_effort_live_in_each_accounts_sheet_opened_with_configure() {
    let _serial = serial();
    let dir = project("account-sheet");
    let mut store = Store::in_memory().unwrap();
    store.accounts_root = Some(dir.join(".accounts"));
    store.home = None;
    let work = store.add_account("claude", "Trabajo").unwrap();
    let mut h = app_with(store, Some(dir.clone()));
    wait_until(&mut h, "detección de agentes", |a| {
        !a.detecting.load(std::sync::atomic::Ordering::SeqCst)
    });
    h.state().agents.lock().unwrap().insert(
        "claude".into(),
        agents::Detection {
            path: Some("/usr/local/bin/claude".into()),
            version: None,
        },
    );
    h.key_press_modifiers(CMD, Key::Comma);
    h.run_steps(3);
    h.get_by_label_contains("Agentes").click();
    h.run_steps(3);
    // La lista de cuentas no enseña el modelo ni el esfuerzo hasta pulsar «Configurar». (Lo
    // que ya haya en pantalla, como la tarjeta de un agente sin cuentas, se cuenta antes.)
    let efforts_before = h
        .query_all_by_label_contains("Esfuerzo · En general")
        .count();
    let mine = |h: &Harness<'_, App>| {
        h.query_all_by_role(egui::accesskit::Role::ComboBox)
            .filter(|n| n.value().as_deref() == Some("Tu configuración"))
            .count()
    };
    let combos_before = mine(&h);

    // «Configurar» de la segunda cuenta (la primera es la principal).
    h.query_all_by_label("Configurar")
        .nth(1)
        .expect("el botón de la cuenta Trabajo")
        .click_accesskit();
    h.run_steps(3);
    assert_eq!(
        h.query_all_by_label_contains("Esfuerzo · En general")
            .count(),
        efforts_before + 1,
        "solo la ficha abierta"
    );
    assert_eq!(mine(&h), combos_before + 2, "modelo y esfuerzo de la ficha");
    // El esfuerzo general de esta cuenta (el segundo desplegable de la ficha): «Tu
    // configuración» → «Alto».
    h.query_all_by_role(egui::accesskit::Role::ComboBox)
        .filter(|n| n.value().as_deref() == Some("Tu configuración"))
        .nth(combos_before + 1)
        .expect("el desplegable de esfuerzo")
        .click_accesskit();
    h.run_steps(3);
    h.get_by_label("Alto").click_accesskit();
    h.run_steps(3);
    let store = h.state().store.as_ref().unwrap();
    let work = store
        .accounts("claude")
        .into_iter()
        .find(|a| a.id == work.id)
        .unwrap();
    assert_eq!(
        store.account_launch_own(&work, "effort", None).as_deref(),
        Some("high"),
        "se guardó en la cuenta"
    );
    let main = &store.accounts("claude")[0];
    assert_eq!(
        store.account_launch_own(main, "effort", None),
        None,
        "la principal no cambió"
    );
}

#[test]
fn a_gemini_key_is_added_from_settings_without_its_own_folder() {
    use forge_core::secrets::{MemoryStore, SecretStore};
    let _serial = serial();
    let dir = project("gemini-account");
    let mut store = Store::in_memory().unwrap();
    store.accounts_root = Some(dir.join(".accounts"));
    store.home = None;
    let mut h = app_with(store, Some(dir.clone()));
    let keys = std::sync::Arc::new(MemoryStore::default());
    h.state_mut().secrets = keys.clone();
    wait_until(&mut h, "detección de agentes", |a| {
        !a.detecting.load(std::sync::atomic::Ordering::SeqCst)
    });
    for program in ["claude", "gemini"] {
        h.state().agents.lock().unwrap().insert(
            program.into(),
            agents::Detection {
                path: Some(format!("/usr/local/bin/{program}").into()),
                version: None,
            },
        );
    }
    h.key_press_modifiers(CMD, Key::Comma);
    h.run_steps(3);
    h.get_by_label_contains("Agentes").click();
    h.run_steps(3);
    // Gemini CLI solo tiene cuentas con clave: no hay «Añadir cuenta» para él, solo para los
    // agentes con login que haya (Claude, y Codex si está instalado en esta máquina).
    let with_login = {
        let found = h.state().agents.lock().unwrap();
        ["claude", "codex"]
            .iter()
            .filter(|p| found.get(**p).is_some_and(|d| d.path.is_some()))
            .count()
    };
    assert_eq!(
        h.query_all_by_label_contains("Añadir cuenta").count(),
        with_login
    );
    h.get_by_label_contains("Añadir clave de Gemini").focus();
    h.run_steps(2);
    h.key_press(Key::Enter);
    h.run_steps(3);
    assert_eq!(h.state().api_form.as_ref().unwrap().provider(), "gemini");
    h.state_mut().api_form = Some(settings::ApiForm::filled(
        "gemini",
        "gemini",
        "AIza-prueba",
        "",
        "",
    ));
    h.run_steps(3);
    h.get_by_label("Añadir modelo").focus();
    h.run_steps(2);
    h.key_press(Key::Enter);
    h.run_steps(5);
    let accounts = h.state().store.as_ref().unwrap().accounts("gemini");
    assert_eq!(accounts.len(), 2, "la principal y la de clave");
    let added = &accounts[1];
    assert_eq!(added.provider.as_deref(), Some("gemini"));
    assert!(added.dir.is_none(), "sin carpeta propia");
    assert_eq!(
        keys.get(&added.secret_id()).unwrap().as_deref(),
        Some("AIza-prueba")
    );
    assert!(
        !dir.join(".accounts").exists(),
        "no se creó ninguna carpeta"
    );
    assert!(h.query_by_label_contains("AIza-prueba").is_none());
    // Su ficha no trae modelo ni esfuerzo de arranque: Forge no los aplica a Gemini CLI.
    let efforts = h
        .query_all_by_label_contains("Esfuerzo · En general")
        .count();
    let last = h.query_all_by_label("Configurar").count() - 1;
    h.query_all_by_label("Configurar")
        .nth(last)
        .expect("el botón Configurar de la cuenta de Gemini")
        .click_accesskit();
    h.run_steps(3);
    assert_eq!(
        h.query_all_by_label_contains("Esfuerzo · En general")
            .count(),
        efforts,
        "sin selectores inútiles"
    );
    assert!(
        h.query_by_label_contains("solo está la clave de la cuenta")
            .is_some()
    );
}

#[test]
fn the_model_is_picked_from_the_list_the_api_offers_after_testing_the_key() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    let _serial = serial();
    // Un servicio local: acepta la prueba (POST) y devuelve la lista de modelos (GET).
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for _ in 0..2 {
            let Ok((mut socket, _)) = listener.accept() else {
                return;
            };
            let mut buf = [0u8; 4096];
            let n = socket.read(&mut buf).unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..n]).to_string();
            let body = if request.starts_with("GET /v1/models") {
                r#"{"data":[{"id":"m-uno"},{"id":"m-dos"}]}"#
            } else {
                "{}"
            };
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(reply.as_bytes());
        }
    });
    let dir = project("api-model-list");
    let mut store = Store::in_memory().unwrap();
    store.accounts_root = Some(dir.join(".accounts"));
    store.home = None;
    let mut h = app_with(store, Some(dir.clone()));
    h.state_mut().secrets = std::sync::Arc::new(forge_core::secrets::MemoryStore::default());
    wait_until(&mut h, "detección de agentes", |a| {
        !a.detecting.load(std::sync::atomic::Ordering::SeqCst)
    });
    h.state().agents.lock().unwrap().insert(
        "claude".into(),
        agents::Detection {
            path: Some("/usr/local/bin/claude".into()),
            version: None,
        },
    );
    h.key_press_modifiers(CMD, Key::Comma);
    h.run_steps(3);
    h.get_by_label_contains("Agentes").click();
    h.run_steps(3);
    h.get_by_label_contains("Añadir modelo por API").focus();
    h.run_steps(2);
    h.key_press(Key::Enter);
    h.run_steps(3);
    // Una dirección propia (el servicio local), con su modelo, ya rellenada.
    h.state_mut().api_form = Some(settings::ApiForm::filled(
        "claude", "custom", "sk-local", &url, "m-uno",
    ));
    h.run_steps(3);
    h.get_by_label("Probar clave").focus();
    h.run_steps(2);
    h.key_press(Key::Enter);
    wait_until(&mut h, "la lista de modelos", |a| {
        a.api_form
            .as_ref()
            .is_some_and(|f| f.models() == ["m-uno", "m-dos"])
    });
    h.run_steps(3);
    // Se abre el desplegable de modelos y se elige el segundo.
    h.query_all_by_role(egui::accesskit::Role::ComboBox)
        .find(|n| n.value().as_deref() == Some("m-uno"))
        .expect("el desplegable de modelos")
        .click_accesskit();
    h.run_steps(3);
    h.get_by_label("m-dos").click_accesskit();
    h.run_steps(3);
    h.get_by_label("Añadir modelo").focus();
    h.run_steps(2);
    h.key_press(Key::Enter);
    h.run_steps(5);
    let accounts = h.state().store.as_ref().unwrap().accounts("claude");
    let added = accounts.last().expect("la cuenta nueva");
    assert_eq!(added.provider.as_deref(), Some("custom"));
    assert_eq!(added.model.as_deref(), Some("m-dos"), "el modelo elegido");
    assert_eq!(added.base_url.as_deref(), Some(url.as_str()));
}

#[test]
fn an_api_model_is_added_from_settings_and_its_key_stays_in_the_keychain() {
    use forge_core::secrets::{MemoryStore, SecretStore};
    let _serial = serial();
    let dir = project("api-account");
    let mut store = Store::in_memory().unwrap();
    store.accounts_root = Some(dir.join(".accounts"));
    store.home = None;
    let mut h = app_with(store, Some(dir.clone()));
    let keys = std::sync::Arc::new(MemoryStore::default());
    h.state_mut().secrets = keys.clone();
    wait_until(&mut h, "detección de agentes", |a| {
        !a.detecting.load(std::sync::atomic::Ordering::SeqCst)
    });
    h.state().agents.lock().unwrap().insert(
        "claude".into(),
        agents::Detection {
            path: Some("/usr/local/bin/claude".into()),
            version: None,
        },
    );
    h.key_press_modifiers(CMD, Key::Comma);
    h.run_steps(3);
    h.get_by_label_contains("Agentes").click();
    h.run_steps(3);
    let logins = h.query_all_by_label("Iniciar sesión").count();
    // El botón está más abajo de lo que se ve: se llega con el foco, como con el teclado.
    h.get_by_label_contains("Añadir modelo por API").focus();
    h.run_steps(2);
    h.key_press(Key::Enter);
    h.run_steps(3);
    assert!(h.state().api_form.is_some(), "el formulario se abre");
    // El proveedor se elige en un desplegable: se abre y se elige DeepSeek (y Kimi está).
    // Está más abajo de lo que se ve: se abre por accesibilidad, sin puntero.
    h.query_all_by_role(egui::accesskit::Role::ComboBox)
        .find(|n| n.value().as_deref() == Some("Claude (Anthropic)"))
        .expect("el desplegable de proveedor")
        .click_accesskit();
    h.run_steps(3);
    assert!(h.query_by_label("Kimi").is_some(), "Kimi está en la lista");
    h.get_by_label("DeepSeek").click_accesskit();
    h.run_steps(3);
    assert_eq!(h.state().api_form.as_ref().unwrap().provider(), "deepseek");
    h.run_steps(3);
    // Sin clave no se puede añadir, y se puede probar la clave antes.
    assert!(h.query_by_label("Añadir modelo").is_some());
    assert!(h.query_by_label("Probar clave").is_some());
    h.query_all_by_role(egui::accesskit::Role::PasswordInput)
        .next()
        .expect("el campo de la clave es oculto")
        .focus();
    h.run_steps(2);
    h.input_mut()
        .events
        .push(egui::Event::Text("sk-ds-prueba".into()));
    h.run_steps(3);
    h.get_by_label("Añadir modelo").focus();
    h.run_steps(2);
    h.key_press(Key::Enter);
    h.run_steps(5);
    let accounts = h.state().store.as_ref().unwrap().accounts("claude");
    assert_eq!(accounts.len(), 2);
    assert_eq!(accounts[1].provider.as_deref(), Some("deepseek"));
    assert_eq!(
        keys.get(&accounts[1].secret_id()).unwrap().as_deref(),
        Some("sk-ds-prueba")
    );
    assert!(
        h.query_by_label_contains("sk-ds-prueba").is_none(),
        "la clave no se muestra"
    );
    // La cuenta de clave no tiene login: no aparece otro «Iniciar sesión».
    assert_eq!(h.query_all_by_label("Iniciar sesión").count(), logins);
    // Cambiar la clave: está en la ficha de la cuenta (Configurar), no a la vista; la nueva
    // reemplaza a la del llavero y tampoco se muestra.
    assert!(h.query_by_label("Cambiar clave").is_none());
    h.query_all_by_label("Configurar")
        .nth(1)
        .expect("el botón de la cuenta de clave (la primera es la principal)")
        .click_accesskit();
    h.run_steps(3);
    h.get_by_label("Cambiar clave").focus();
    h.run_steps(2);
    h.key_press(Key::Enter);
    h.run_steps(3);
    h.query_all_by_role(egui::accesskit::Role::PasswordInput)
        .next()
        .expect("el campo de la clave nueva es oculto")
        .focus();
    h.run_steps(2);
    h.input_mut()
        .events
        .push(egui::Event::Text("sk-ds-nueva".into()));
    h.run_steps(3);
    h.get_by_label("Guardar clave").focus();
    h.run_steps(2);
    h.key_press(Key::Enter);
    h.run_steps(5);
    assert_eq!(
        keys.get(&accounts[1].secret_id()).unwrap().as_deref(),
        Some("sk-ds-nueva")
    );
    assert!(h.query_by_label_contains("sk-ds-nueva").is_none());
}

#[test]
fn renaming_a_new_account_is_cheap() {
    let _serial = serial();
    let dir = project("account-rename");
    let mut store = Store::in_memory().unwrap();
    store.accounts_root = Some(dir.join(".accounts"));
    store.home = None;
    let mut h = app_with(store, Some(dir.clone()));
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    h.state_mut()
        .apply(&ctx, UiCmd::AccountAdd("claude".into()), area);
    // Las cuentas solo se ven con `claude` instalado (en CI no lo está): tras la detección
    // de fondo, que no lo vuelva a pisar.
    wait_until(&mut h, "detección de agentes", |a| {
        !a.detecting.load(std::sync::atomic::Ordering::SeqCst)
    });
    h.state().agents.lock().unwrap().insert(
        "claude".into(),
        agents::Detection {
            path: Some("/usr/local/bin/claude".into()),
            version: None,
        },
    );
    h.key_press_modifiers(CMD, Key::Comma);
    h.run_steps(3);
    h.get_by_label_contains("Agentes").click();
    h.run_steps(3);
    let before = std::fs::read_dir(dir.join(".accounts")).unwrap().count();
    let start = Instant::now();
    let new = h.state().store.as_ref().unwrap().accounts("claude")[1]
        .name
        .clone();
    h.query_all_by_role(egui::accesskit::Role::TextInput)
        .find(|n| n.value().as_deref() == Some(new.as_str()))
        .expect("el campo del nombre")
        .focus();
    h.run_steps(2);
    h.input_mut()
        .events
        .push(egui::Event::Text(" de la empresa".into()));
    // El cursor parpadea mientras se escribe: muchos fotogramas seguidos.
    h.run_steps(120);
    h.key_press(Key::Enter);
    h.run_steps(10);
    let took = start.elapsed();
    let name = h.state().store.as_ref().unwrap().accounts("claude")[1]
        .name
        .clone();
    assert_eq!(name, format!("{new} de la empresa"));
    assert!(took < Duration::from_secs(10), "renombrar tardó {took:?}");
    assert_eq!(
        std::fs::read_dir(dir.join(".accounts")).unwrap().count(),
        before,
        "renombrar no crea carpetas"
    );
}

/// Con otra cuenta elegida en el proyecto, un `claude` escrito a mano en una terminal
/// nueva usa su carpeta (CLAUDE_CONFIG_DIR).
#[test]
fn a_chosen_account_reaches_new_terminals_of_the_project() {
    let _serial = serial();
    let dir = project("accounts");
    let mut store = Store::in_memory().unwrap();
    store.accounts_root = Some(dir.join(".accounts"));
    store.home = None;
    let mut h = app_with(store, Some(dir.clone()));
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    h.state_mut()
        .apply(&ctx, UiCmd::AccountAdd("claude".into()), area);
    let work = h.state().store.as_ref().unwrap().accounts("claude")[1].clone();
    h.state()
        .store
        .as_ref()
        .unwrap()
        .set_account_launch_pref(&work, "model", None, "sonnet")
        .unwrap();
    h.state()
        .store
        .as_ref()
        .unwrap()
        .set_account_launch_pref(&work, "effort", None, "high")
        .unwrap();
    h.state_mut()
        .apply(&ctx, UiCmd::UseAccount("claude".into(), 1), area);
    assert_eq!(
        h.state().launch_state(&dir).get("claude"),
        Some(&("sonnet".into(), "high".into())),
        "la terminal nueva recibe los ajustes de la cuenta elegida"
    );
    let w = ws(h.state());
    assert!(w.has_accounts("claude"));
    assert_eq!(w.account_for("claude", None).map(|a| a.id), Some(1));
    assert!(dir.join(".accounts/claude-1").is_dir());

    h.state_mut().workspaces[0].new_tab(&ctx);
    assert_eq!(ws(h.state()).panel_count(), 2);
    wait_until(&mut h, "shell listo", |a| {
        ws(a).is_quiet(Duration::from_millis(500))
    });
    let show = if cfg!(windows) {
        "\"$(Split-Path -Leaf $env:CLAUDE_CONFIG_DIR)zz\""
    } else {
        "echo \"${CLAUDE_CONFIG_DIR##*/}\"zz"
    };
    h.event(egui::Event::Text(show.into()));
    h.key_press(Key::Enter);
    wait_until(&mut h, "la terminal ve la cuenta", |a| {
        ws(a).shell_text().contains("claude-1zz")
    });

    // Una cuenta con terminales abiertas no se borra; sin ellas, sí (y su carpeta).
    h.state_mut()
        .apply(&ctx, UiCmd::UseAccount("claude".into(), 0), area);
    h.state_mut()
        .apply(&ctx, UiCmd::AccountDelete("claude".into(), 1), area);
    assert!(!dir.join(".accounts/claude-1").exists());
    assert!(!ws(h.state()).has_accounts("claude"));
}

/// El formulario de Guard guarda solo poco después de un cambio, sin botón.
#[test]
fn the_guard_form_saves_by_itself() {
    let _serial = serial();
    let dir = project("guard-form");
    let mut h = app(dir.clone());
    let ctx = h.ctx.clone();
    super::settings::show_tab(&ctx, super::settings::SettingsTab::Project);
    h.state_mut().settings_open = true;
    h.run_steps(3);
    // Bajar hasta "Secretos y archivos".
    h.hover_at(egui::pos2(640.0, 400.0));
    h.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: Vec2::new(0.0, -500.0),
        modifiers: egui::Modifiers::NONE,
        phase: egui::TouchPhase::Move,
    });
    h.run_steps(5);
    h.get_by_label("Bloquear archivos .env").click();
    let rules = dir.join(".forge/rules.toml");
    wait_until(&mut h, "se guarda solo", |_| {
        std::fs::read_to_string(&rules).is_ok_and(|t| t.contains("block_env_files = false"))
    });
    // Lo que había en el archivo sigue (el check de tests del proyecto de prueba).
    let text = std::fs::read_to_string(&rules).unwrap();
    assert!(text.contains("id = \"tests\""), "{text}");
}

/// Agentes del proyecto desde Ajustes: desactivar uno lo quita de la barra lateral.
#[test]
fn turning_an_agent_off_in_settings_hides_it() {
    let _serial = serial();
    let dir = project("agents-form");
    std::fs::write(
        dir.join(".forge/agents.toml"),
        "[[agents]]\nid = \"fake\"\nname = \"Agente de prueba\"\ncommand = \"sleep 60\"\n",
    )
    .unwrap();
    let mut h = app(dir.clone());
    let ctx = h.ctx.clone();
    assert!(
        ws(h.state())
            .project
            .agents
            .iter()
            .any(|a| a.id == "fake" && a.enabled)
    );
    super::settings::show_tab(&ctx, super::settings::SettingsTab::Project);
    h.state_mut().settings_open = true;
    h.run_steps(3);
    // Desactivar el propio (el formulario está más abajo: se cambia su estado y se espera
    // a que se guarde solo, como al pulsar la casilla).
    let g = h
        .state_mut()
        .agents_form
        .as_mut()
        .expect("formulario de agentes cargado");
    g.form.iter_mut().find(|a| a.id == "fake").unwrap().enabled = false;
    wait_until(&mut h, "se guarda y se recarga", |a| {
        ws(a)
            .project
            .agents
            .iter()
            .any(|x| x.id == "fake" && !x.enabled)
    });
    let text = std::fs::read_to_string(dir.join(".forge/agents.toml")).unwrap();
    assert!(text.contains("enabled = false"), "{text}");
}

/// Un proceso añadido en Ajustes aparece en la barra lateral sin recargar a mano.
#[test]
fn a_process_added_in_settings_shows_up() {
    let _serial = serial();
    let dir = project("processes-form");
    let mut h = app(dir.clone());
    let ctx = h.ctx.clone();
    super::settings::show_tab(&ctx, super::settings::SettingsTab::Project);
    h.state_mut().settings_open = true;
    h.run_steps(3);
    let g = h
        .state_mut()
        .processes_form
        .as_mut()
        .expect("formulario de procesos cargado");
    g.form.processes.push(forge_core::project::ProcessForm {
        id: "api".into(),
        name: "API".into(),
        command: "sleep 60".into(),
        ..Default::default()
    });
    wait_until(&mut h, "se guarda y se recarga", |a| {
        ws(a).project.config.processes.iter().any(|p| p.id == "api")
    });
    assert!(
        ws(h.state()).processes.get("api").is_some(),
        "en el panel PROCESOS"
    );
}

/// Memoria, hilos y descriptores del proceso: (RSS en bytes, hilos, archivos abiertos).
fn usage() -> (u64, u64, usize) {
    let fds = std::fs::read_dir("/dev/fd").map(|d| d.count()).unwrap_or(0);
    #[cfg(target_os = "macos")]
    {
        let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
        // SAFETY: proc_pidinfo escribe como máximo `size` bytes en `info`, que es POD.
        let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
        let written = unsafe {
            libc::proc_pidinfo(
                std::process::id() as libc::c_int,
                libc::PROC_PIDTASKINFO,
                0,
                (&mut info as *mut libc::proc_taskinfo).cast(),
                size,
            )
        };
        assert_eq!(written, size);
        (info.pti_resident_size, info.pti_threadnum as u64, fds)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let field = |name: &str| {
            status
                .lines()
                .find_map(|l| l.strip_prefix(name))
                .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
                .unwrap()
        };
        (field("VmRSS:") * 1024, field("Threads:"), fds)
    }
}

/// Abrir y cerrar terminales una y otra vez no deja nada atrás: los hilos y los archivos
/// abiertos vuelven a su nivel y la memoria no crece con cada vuelta. Corre en un proceso
/// propio (`memory_stays_flat_inner`): los demás tests abren hilos y archivos a la vez.
#[test]
#[cfg_attr(
    windows,
    ignore = "measures with /proc and /dev/fd; Windows needs GetProcessMemoryInfo and handle counts"
)]
fn opening_and_closing_terminals_does_not_leak() {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "app::e2e::memory_stays_flat_inner",
            "--exact",
            "--ignored",
            "--test-threads=1",
            "--nocapture",
        ])
        .output()
        .unwrap();
    let log =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{log}");
    assert!(log.contains("1 passed"), "no corrió el test interno: {log}");
}

#[test]
#[ignore = "lo lanza opening_and_closing_terminals_does_not_leak en su propio proceso"]
fn memory_stays_flat_inner() {
    let mut h = app(project("leaks"));
    let cycle = |h: &mut Harness<'_, App>, n: usize| {
        for _ in 0..n {
            h.key_press_modifiers(CMD, Key::D);
            h.run_steps(3);
            h.key_press_modifiers(CMD, Key::W);
            h.run_steps(3);
        }
        assert_eq!(ws(h.state()).panel_count(), 1);
    };
    // Calentar: cachés de egui, fuentes, el primer shell.
    cycle(&mut h, 5);
    let settle = |h: &mut Harness<'_, App>, (_, threads, fds): (u64, u64, usize)| {
        // Los hilos lectores terminan cuando el shell cerrado suelta su PTY.
        let start = Instant::now();
        loop {
            h.run_steps(2);
            let now = usage();
            if now.1 <= threads + 2 && now.2 <= fds + 2 {
                return now;
            }
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "hilos o archivos sin cerrar: antes {threads} hilos y {fds} archivos, ahora {} y {}",
                now.1,
                now.2
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let before = settle(&mut h, usage());
    cycle(&mut h, 40);
    let after = settle(&mut h, before);
    let grown = after.0.saturating_sub(before.0) / (1 << 20);
    eprintln!(
        "40 terminales abiertas y cerradas: RSS {} → {} MB, hilos {} → {}, archivos {} → {}",
        before.0 >> 20,
        after.0 >> 20,
        before.1,
        after.1,
        before.2,
        after.2
    );
    // ponytail: margen amplio para el asignador; una fuga por terminal (su rejilla, su
    // historial) pasaría de largo.
    assert!(grown < 40, "la memoria creció {grown} MB en 40 terminales");
}

/// Si otra sesión de agente trabaja en la misma rama, la cabecera del panel muestra una advertencia.
#[test]
fn branch_conflict_shows_warning_in_panel_header() {
    let _serial = serial();
    let dir = project("branch-conflict-ui");
    std::fs::write(
        dir.join(".forge/agents.toml"),
        "[[agents]]\nid = \"fake\"\nname = \"Agente de prueba\"\ncommand = \"sleep 60\"\n",
    )
    .unwrap();
    let mut h = app(dir.clone());
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    h.state_mut()
        .apply(&ctx, UiCmd::AgentClick("fake".into(), false), area);
    h.run_steps(3);

    // Registramos otra sesión en la base de datos de Forge en la rama actual ("main")
    h.state()
        .store
        .as_ref()
        .unwrap()
        .register_agent_session("other-session-codex", &dir, "main", "codex", None)
        .unwrap();

    h.state_mut().last_sessions_sync = None;
    h.run_steps(3);

    // El widget_info o texto accesible de la cabecera del panel muestra la advertencia
    assert!(
        h.query_by_label_contains("Otra sesión de codex").is_some()
            || h.query_by_label_contains("Another session of codex")
                .is_some(),
        "muestra el aviso de colisión en la cabecera"
    );

    // Si la otra sesión se elimina
    h.state()
        .store
        .as_ref()
        .unwrap()
        .remove_agent_session("other-session-codex")
        .unwrap();
    h.state_mut().last_sessions_sync = None;
    h.run_steps(3);
    assert!(
        h.query_by_label_contains("Otra sesión de codex").is_none()
            && h.query_by_label_contains("Another session of codex")
                .is_none()
    );
}

/// El cajón derecho se ensancha y se estrecha arrastrando su borde, con un mínimo, y el
/// ancho se recuerda para la próxima vez.
#[test]
fn dragging_the_drawer_edge_resizes_it_and_remembers_the_width() {
    let _serial = serial();
    let dir = project("drawer-width");
    let store = Store::in_memory().unwrap();
    let mut h = app_with(store, Some(dir));
    h.get_by_label("Archivos del proyecto").click();
    h.run_steps(3);
    assert_eq!(h.state().drawer_width, GUARD_WIDTH);
    let edge = egui::pos2(1280.0 - GUARD_WIDTH, 400.0);
    let button = |pos, pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    };
    let drag = |h: &mut Harness<'_, App>, from: egui::Pos2, to: egui::Pos2| {
        h.event(egui::Event::PointerMoved(from));
        h.run_steps(2);
        h.event(button(from, true));
        h.run_steps(2);
        for k in 1..=4 {
            h.event(egui::Event::PointerMoved(
                from + (to - from) * k as f32 / 4.0,
            ));
            h.run_steps(1);
        }
        h.event(button(to, false));
        h.run_steps(3);
    };
    // Hacia la izquierda: más ancho.
    drag(&mut h, edge, egui::pos2(edge.x - 100.0, 400.0));
    assert_eq!(h.state().drawer_width, GUARD_WIDTH + 100.0);
    assert_eq!(
        h.state_mut()
            .db(|s| s.setting("drawer_width"))
            .flatten()
            .as_deref(),
        Some("540")
    );
    // Hacia la derecha de sobra: se queda en el mínimo.
    let edge = egui::pos2(1280.0 - h.state().drawer_width, 400.0);
    drag(&mut h, edge, egui::pos2(1270.0, 400.0));
    assert_eq!(h.state().drawer_width, DRAWER_MIN);
}

#[test]
fn the_saved_drawer_width_is_restored_on_start() {
    let _serial = serial();
    let store = Store::in_memory().unwrap();
    store.set_setting("drawer_width", "500").unwrap();
    let h = app_with(store, Some(project("drawer-restore")));
    assert_eq!(h.state().drawer_width, 500.0);
}

/// Con el cajón estrecho, un nombre que no cabe se recorta y el entero sale al pasar el ratón;
/// uno que cabe no lleva ayuda.
#[test]
fn a_long_file_name_shows_in_full_on_hover_when_the_drawer_is_narrow() {
    let _serial = serial();
    let dir = project("narrow-tree");
    let long = "un-nombre-de-archivo-muy-pero-muy-largo-para-un-cajon-estrecho.md";
    std::fs::write(dir.join(long), "# x\n").unwrap();
    let mut h = app(dir);
    h.state_mut().drawer_width = 240.0;
    h.get_by_label("Archivos del proyecto").click();
    h.run_steps(3);
    wait_until(&mut h, "árbol de archivos", |a| {
        ws(a).files.listing.contains_key("")
    });
    h.run_steps(2);
    assert_eq!(h.query_all_by_label(long).count(), 1, "sin ratón encima");
    h.get_by_label(long).hover();
    h.run_steps(8);
    assert!(
        h.query_all_by_label(long).count() >= 2,
        "el nombre entero sale en la ayuda"
    );
    h.get_by_label("main.ts").hover();
    h.run_steps(8);
    assert_eq!(
        h.query_all_by_label("main.ts").count(),
        1,
        "cabe: sin ayuda"
    );
}

#[test]
fn the_tree_indents_less_when_narrow() {
    assert_eq!(files_panel::level_indent(500.0), 14.0);
    assert_eq!(files_panel::level_indent(260.0), 8.0);
}

/// Con el autoguardado encendido, lo escrito se guarda solo tras una pausa; apagado, nunca.
#[test]
fn autosave_writes_the_file_after_a_pause_only_when_enabled() {
    let _serial = serial();
    let dir = project("autosave");
    let mut h = app(dir.clone());
    h.state_mut().autosave = false;
    h.get_by_label("Archivos del proyecto").click();
    h.run_steps(3);
    let ctx = h.ctx.clone();
    h.state_mut()
        .apply_files(&ctx, UiCmd::FilesOpen("main.ts".into()));
    h.run_steps(2);
    let edit = |h: &mut Harness<'_, App>, text: &str| {
        ws_mut(h.state_mut())
            .files
            .viewer
            .as_mut()
            .expect("archivo abierto")
            .content = text.into();
    };
    // Apagado: pasa el tiempo y el disco sigue igual.
    edit(&mut h, "export const apagado = 1;\n");
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(1600) {
        h.run_steps(2);
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !std::fs::read_to_string(dir.join("main.ts"))
            .unwrap()
            .contains("apagado"),
        "sin autoguardado no se escribe solo"
    );
    // Encendido: tras la pausa se guarda sin pulsar nada.
    h.state_mut().autosave = true;
    edit(&mut h, "export const encendido = 2;\n");
    wait_until(&mut h, "autoguardado", |_| {
        std::fs::read_to_string(dir.join("main.ts")).is_ok_and(|t| t.contains("encendido"))
    });
    h.run_steps(2);
    let v = ws(h.state()).files.viewer.as_ref().unwrap();
    assert_eq!(v.content, v.saved, "queda como guardado");
}

#[test]
fn autosave_is_on_by_default_and_remembered_when_off() {
    let _serial = serial();
    // Una instalación que nunca tocó el ajuste lo tiene encendido, como VS Code sin botón de guardar.
    let h = app_with(
        Store::in_memory().unwrap(),
        Some(project("autosave-default")),
    );
    assert!(h.state().autosave, "el autoguardado viene encendido");
    // Quien lo encendió antes lo sigue teniendo.
    let store = Store::in_memory().unwrap();
    store.set_setting("autosave", "1").unwrap();
    let h = app_with(store, Some(project("autosave-on")));
    assert!(h.state().autosave);
    // Y quien lo apagó lo sigue teniendo apagado.
    let store = Store::in_memory().unwrap();
    store.set_setting("autosave", "").unwrap();
    let h = app_with(store, Some(project("autosave-off")));
    assert!(!h.state().autosave, "apagarlo se recuerda");
}

/// Con el autoguardado (por defecto), abrir «Cambios» justo después de escribir ya enseña lo
/// escrito: se guarda antes de calcular el diff, sin esperar la pausa.
#[test]
fn changes_show_what_was_just_typed_with_autosave() {
    let _serial = serial();
    let dir = project("autosave-diff");
    let mut h = app(dir.clone());
    h.get_by_label("Archivos del proyecto").click();
    h.run_steps(3);
    let ctx = h.ctx.clone();
    h.state_mut()
        .apply_files(&ctx, UiCmd::FilesOpen("main.ts".into()));
    h.run_steps(2);
    ws_mut(h.state_mut()).files.viewer.as_mut().unwrap().content =
        "export const recien = 3;\n".into();
    h.run_steps(1);
    h.get_by_label("Cambios").click();
    h.run_steps(2);
    let v = ws(h.state()).files.viewer.as_ref().unwrap();
    assert!(v.diff.contains("+export const recien = 3;"), "{}", v.diff);
    assert_eq!(v.content, v.saved, "quedó guardado");
}

/// Como en VS Code: al seleccionar arrastrando y salir por debajo del editor, el texto se
/// desplaza solo mientras se mantiene ahí y la selección lo sigue (para copiar un archivo entero).
#[test]
fn dragging_a_selection_past_the_editor_bottom_scrolls_it() {
    let _serial = serial();
    let dir = project("editor-drag");
    let text: String = (1..=400).map(|n| format!("linea {n}\n")).collect();
    std::fs::write(dir.join("largo.txt"), &text).unwrap();
    let mut h = app(dir);
    h.get_by_label("Archivos del proyecto").click();
    h.run_steps(3);
    let ctx = h.ctx.clone();
    h.state_mut()
        .apply_files(&ctx, UiCmd::FilesOpen("largo.txt".into()));
    h.run_steps(3);
    let editor = h
        .get_by_role(egui::accesskit::Role::MultilineTextInput)
        .rect();
    let start = editor.min + Vec2::new(60.0, 8.0);
    let button = |pos, pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    };
    h.event(egui::Event::PointerMoved(start));
    h.event(button(start, true));
    h.run_steps(2);
    h.event(egui::Event::PointerMoved(start + Vec2::new(0.0, 40.0)));
    h.run_steps(2);
    // Por debajo de la ventana (macOS sigue mandando el arrastre fuera) y quieto ahí.
    let below = egui::pos2(start.x, h.ctx.content_rect().max.y + 30.0);
    h.event(egui::Event::PointerMoved(below));
    h.run_steps(1);
    let selected = |h: &Harness<'_, App>| {
        egui::TextEdit::load_state(&h.ctx, files_panel::editor_id("largo.txt"))
            .and_then(|s| s.cursor.char_range())
            .map_or(0, |r| {
                let r = r.as_sorted_char_range();
                r.end.0 - r.start.0
            })
    };
    let first = selected(&h);
    // Solo pasa el tiempo: sin mover el ratón, la app debe seguir pidiendo fotogramas y
    // desplazando. `run()` avanza solo mientras la app pide repintar, como la ventana real.
    for _ in 0..12 {
        std::thread::sleep(Duration::from_millis(50));
        h.run_ok();
    }
    let after = selected(&h);
    assert!(
        after > first + 400,
        "la selección no siguió bajando con el ratón quieto bajo el editor ({first} → {after} caracteres)"
    );
    h.event(button(below, false));
    h.run_steps(2);
}

/// ⌘F abre la búsqueda en el archivo si el foco está en el editor (si no, sigue siendo la de la
/// terminal): cuenta las coincidencias sin distinguir mayúsculas, Intro salta a la siguiente,
/// ⇧Intro a la anterior y Esc la cierra.
#[test]
fn cmd_f_searches_inside_the_open_file() {
    let _serial = serial();
    let mut h = app(project("find-in-file"));
    h.get_by_label("Archivos del proyecto").click();
    h.run_steps(3);
    let ctx = h.ctx.clone();
    h.state_mut()
        .apply_files(&ctx, UiCmd::FilesOpen("main.ts".into()));
    h.run_steps(2);
    let text = "alfa beta alfa\nGAMMA ALFA\n";
    {
        let v = ws_mut(h.state_mut()).files.viewer.as_mut().unwrap();
        v.content = text.into();
        v.saved = text.into();
    }
    h.run_steps(2);
    let find_open =
        |h: &Harness<'_, App>| ws(h.state()).files.viewer.as_ref().unwrap().find.is_some();
    let terminal_search = |h: &Harness<'_, App>| {
        h.query_by(|n| n.placeholder() == Some("Buscar en la terminal"))
            .is_some()
    };
    // Con el foco en la terminal, ⌘F sigue buscando en la terminal.
    h.key_press_modifiers(CMD, Key::F);
    h.run_steps(3);
    assert!(
        terminal_search(&h),
        "⌘F en la terminal busca en la terminal"
    );
    assert!(!find_open(&h));
    h.key_press(Key::Escape);
    h.run_steps(3);
    assert!(!terminal_search(&h));
    // Con el foco en el editor, busca en el archivo.
    h.get_by_role(egui::accesskit::Role::MultilineTextInput)
        .click();
    h.run_steps(3);
    h.key_press_modifiers(CMD, Key::F);
    h.run_steps(3);
    assert!(
        find_open(&h),
        "⌘F en el editor abre la búsqueda en el archivo"
    );
    assert!(!terminal_search(&h));
    h.event(egui::Event::Text("alfa".into()));
    h.run_steps(3);
    h.get_by_label("1 de 3");
    h.key_press(Key::Enter);
    h.run_steps(3);
    h.get_by_label("2 de 3");
    h.key_press(Key::Enter);
    h.key_press(Key::Enter);
    h.run_steps(3);
    h.get_by_label("1 de 3");
    h.key_press_modifiers(Modifiers::SHIFT, Key::Enter);
    h.run_steps(3);
    h.get_by_label("3 de 3");
    // Buscar no toca el texto.
    assert_eq!(ws(h.state()).files.viewer.as_ref().unwrap().content, text);
    // Sin coincidencias se dice.
    h.event(egui::Event::Text("zzz".into()));
    h.run_steps(3);
    h.get_by_label("0 de 0");
    h.key_press(Key::Escape);
    h.run_steps(3);
    assert!(!find_open(&h), "Esc cierra la búsqueda");
}

#[test]
fn find_matches_ignores_case_and_returns_char_ranges() {
    assert_eq!(
        files_panel::find_matches("Año ALFA alfa", "alfa"),
        vec![(4, 8), (9, 13)]
    );
    assert!(files_panel::find_matches("abc", "").is_empty());
}

/// Las coincidencias se calculan antes de que el editor aplique la tecla del fotograma: si una
/// edición deja una vieja empezando en un salto de línea, pintarla no puede romper nada.
#[test]
fn find_rects_survive_matches_left_behind_by_an_edit() {
    let ctx = egui::Context::default();
    let mut out = ctx.run_ui(Default::default(), |ui| {
        let galley = ui.ctx().fonts_mut(|f| {
            f.layout_no_wrap(
                "foo \nbar".into(),
                egui::FontId::monospace(13.0),
                egui::Color32::WHITE,
            )
        });
        let all = egui::Rangef::new(f32::NEG_INFINITY, f32::INFINITY);
        let rects = files_panel::find_rects(&galley, egui::Pos2::ZERO, &[(4, 7)], all, 0);
        assert!(rects.len() <= 1);
        // Fuera de la vista solo se calcula la actual.
        let row = galley.rows[0].height();
        let first = egui::Rangef::new(0.0, row - 1.0);
        let galley = ui.ctx().fonts_mut(|f| {
            f.layout_no_wrap(
                "ab\nab\nab".into(),
                egui::FontId::monospace(13.0),
                egui::Color32::WHITE,
            )
        });
        let matches = [(0, 2), (3, 5), (6, 8)];
        let ks = |r: Vec<(usize, egui::Rect)>| r.into_iter().map(|(k, _)| k).collect::<Vec<_>>();
        assert_eq!(
            ks(files_panel::find_rects(
                &galley,
                egui::Pos2::ZERO,
                &matches,
                all,
                0
            )),
            [0, 1, 2]
        );
        assert_eq!(
            ks(files_panel::find_rects(
                &galley,
                egui::Pos2::ZERO,
                &matches,
                first,
                2
            )),
            [0, 2]
        );
    });
    // Las texturas del fotograma no se usan: se sueltan a propósito.
    out.textures_delta.clear();
}

/// Abre `main.ts` y `otro.rs` en pestañas, con el panel de archivos a la vista.
fn two_tabs(name: &str) -> (Harness<'static, App>, PathBuf) {
    let dir = project(name);
    std::fs::write(dir.join("otro.rs"), "fn otro() {}\n").unwrap();
    let mut h = app(dir.clone());
    // Sin autoguardado (viene encendido): aquí importa lo que queda sin guardar.
    h.state_mut().autosave = false;
    h.get_by_label("Archivos del proyecto").click();
    h.run_steps(3);
    let ctx = h.ctx.clone();
    for path in ["main.ts", "otro.rs"] {
        h.state_mut()
            .apply_files(&ctx, UiCmd::FilesOpen(path.into()));
        h.run_steps(2);
    }
    (h, dir)
}

fn active_file(h: &Harness<'_, App>) -> String {
    ws(h.state()).files.viewer.as_ref().unwrap().path.clone()
}

#[test]
fn open_files_become_tabs_switch_and_close_one() {
    let _serial = serial();
    let (mut h, _dir) = two_tabs("tabs");
    assert_eq!(active_file(&h), "otro.rs", "el último abierto es el activo");
    use egui_kittest::kittest::NodeT;
    let tab = |h: &Harness<'_, App>, name: &str| {
        h.get_by_label(&format!("Pestaña {name}"))
            .accesskit_node()
            .toggled()
            == Some(egui::accesskit::Toggled::True)
    };
    assert!(tab(&h, "otro.rs"));
    assert!(!tab(&h, "main.ts"));
    // Clic en la pestaña: se cambia de archivo.
    h.get_by_label("Pestaña main.ts").click();
    h.run_steps(2);
    assert_eq!(active_file(&h), "main.ts");
    // Abrir otra vez uno que ya está abierto va a su pestaña, sin duplicarla.
    let ctx = h.ctx.clone();
    h.state_mut()
        .apply_files(&ctx, UiCmd::FilesOpen("otro.rs".into()));
    h.run_steps(2);
    assert_eq!(active_file(&h), "otro.rs");
    assert_eq!(h.query_all_by_label("Pestaña otro.rs").count(), 1);
    // Cerrar una pestaña de fondo con cambios sin guardar: se enseña y se pregunta.
    ws_mut(h.state_mut())
        .files
        .viewer
        .as_mut()
        .unwrap()
        .content
        .push_str("// mío\n");
    h.get_by_label("Pestaña main.ts").click();
    h.run_steps(2);
    h.get_by_label("Cerrar otro.rs").click();
    h.run_steps(2);
    assert_eq!(active_file(&h), "otro.rs");
    h.get_by_label("Seguir editando").click();
    h.run_steps(2);
    assert_eq!(
        h.query_all_by_label("Pestaña otro.rs").count(),
        1,
        "sigue abierta"
    );
    h.get_by_label("Cerrar otro.rs").click();
    h.run_steps(2);
    h.get_by_label("Descartar cambios").click();
    h.run_steps(2);
    // Queda la otra; con una sola no hace falta la fila de pestañas.
    assert_eq!(active_file(&h), "main.ts");
    assert!(h.query_by_label("Pestaña main.ts").is_none());
}

/// Cada pestaña tiene su propio historial de deshacer: ⌘Z en una no trae el texto de otra.
#[test]
fn undo_in_one_tab_never_brings_the_text_of_another() {
    let _serial = serial();
    let (mut h, _dir) = two_tabs("tabs-undo");
    h.get_by_label("Pestaña main.ts").click();
    h.run_steps(2);
    h.get_by_role(egui::accesskit::Role::MultilineTextInput)
        .click();
    h.run_steps(2);
    h.event(egui::Event::Text("abc".into()));
    h.run_steps(2);
    assert!(
        ws(h.state())
            .files
            .viewer
            .as_ref()
            .unwrap()
            .content
            .contains("abc")
    );
    h.get_by_label("Pestaña otro.rs").click();
    h.run_steps(2);
    h.get_by_role(egui::accesskit::Role::MultilineTextInput)
        .click();
    h.run_steps(2);
    h.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    h.run_steps(2);
    assert_eq!(
        ws(h.state()).files.viewer.as_ref().unwrap().content,
        "fn otro() {}\n"
    );
}

/// Las pestañas abiertas y la activa vuelven al abrir otra vez el proyecto.
#[test]
fn open_tabs_come_back_when_the_project_opens_again() {
    let _serial = serial();
    let (mut h, dir) = two_tabs("tabs-again");
    h.get_by_label("Pestaña main.ts").click();
    h.run_steps(2);
    let state = ws(h.state()).state();
    assert_eq!(state.open_files, ["main.ts", "otro.rs"]);
    assert_eq!(state.active_file.as_deref(), Some("main.ts"));
    drop(h);
    let store = Store::in_memory().unwrap();
    // Un archivo que ya no existe no vuelve como pestaña.
    let mut saved = state.clone();
    saved.open_files.push("borrado.rs".into());
    store.touch(&dir, "tabs-again").unwrap();
    store.save_workspace(&dir, &saved, 0).unwrap();
    let h = app_with(store, Some(dir));
    assert_eq!(active_file(&h), "main.ts");
    let parked: Vec<_> = ws(h.state())
        .files
        .parked
        .iter()
        .map(|v| v.path.clone())
        .collect();
    assert_eq!(parked, ["otro.rs"]);
    assert!(!ws(h.state()).files.open, "no abre el panel por su cuenta");
}

/// Con el autoguardado puesto, lo que queda en una pestaña de fondo se guarda al cambiar de
/// pestaña: el autoguardado solo corre en la activa.
#[test]
fn autosave_saves_a_tab_when_you_leave_it() {
    let _serial = serial();
    let (mut h, dir) = two_tabs("tabs-autosave");
    h.state_mut().autosave = true;
    h.get_by_label("Pestaña main.ts").click();
    h.run_steps(2);
    ws_mut(h.state_mut()).files.viewer.as_mut().unwrap().content = "export const x = 9;\n".into();
    h.get_by_label("Pestaña otro.rs").click();
    h.run_steps(2);
    assert_eq!(
        std::fs::read_to_string(dir.join("main.ts")).unwrap(),
        "export const x = 9;\n"
    );
}

/// El aviso de cerrar con cambios es de esa vez: si te vas a otra pestaña, al volver ya no está.
#[test]
fn leaving_a_tab_forgets_its_close_prompt() {
    let _serial = serial();
    let (mut h, _dir) = two_tabs("tabs-pending");
    ws_mut(h.state_mut())
        .files
        .viewer
        .as_mut()
        .unwrap()
        .content
        .push_str("// mío\n");
    h.run_steps(2);
    h.get_by_label("Cerrar otro.rs").click();
    h.run_steps(2);
    h.get_by_label("Descartar cambios");
    h.get_by_label("Pestaña main.ts").click();
    h.run_steps(2);
    h.get_by_label("Pestaña otro.rs").click();
    h.run_steps(2);
    assert_eq!(active_file(&h), "otro.rs");
    assert!(h.query_by_label("Descartar cambios").is_none());
}

/// Mandar una carpeta a la papelera cierra las pestañas de lo que había dentro. La papelera
/// solo existe en macOS (`forge_core::files::trash`): en Linux y Windows falla, la carpeta
/// sigue en disco y sus pestañas siguen abiertas, con el error a la vista.
#[test]
fn trashing_a_folder_closes_the_tabs_inside_it() {
    let _serial = serial();
    let (mut h, dir) = two_tabs("tabs-trash");
    std::fs::create_dir_all(dir.join("carpeta")).unwrap();
    std::fs::write(dir.join("carpeta/a.rs"), "a\n").unwrap();
    std::fs::write(dir.join("carpeta/b.rs"), "b\n").unwrap();
    let ctx = h.ctx.clone();
    for path in ["carpeta/a.rs", "carpeta/b.rs"] {
        h.state_mut()
            .apply_files(&ctx, UiCmd::FilesOpen(path.into()));
        h.run_steps(2);
    }
    h.get_by_label("Pestaña main.ts").click();
    h.run_steps(2);
    let parked = |h: &Harness<'_, App>| {
        ws(h.state())
            .files
            .parked
            .iter()
            .map(|v| v.path.clone())
            .collect::<Vec<_>>()
    };
    h.state_mut().trash_path(0, "carpeta");
    h.run_steps(2);
    assert_eq!(active_file(&h), "main.ts");
    if cfg!(target_os = "macos") {
        assert!(!dir.join("carpeta").exists(), "a la papelera");
        assert_eq!(parked(&h), ["otro.rs"]);
    } else {
        assert!(ws(h.state()).files.error.is_some(), "sin papelera se dice");
        assert!(dir.join("carpeta/a.rs").exists());
        assert_eq!(parked(&h), ["otro.rs", "carpeta/a.rs", "carpeta/b.rs"]);
        // Lo que hace `trash_path` cuando la papelera sí funciona.
        ws_mut(h.state_mut()).files.drop_under("carpeta");
        assert_eq!(parked(&h), ["otro.rs"]);
    }
}

/// La lista de terminales de un panel puede ir abajo, en una fila delgada de pestañas (como VS
/// Code), y la terminal gana el ancho que ocupaba la lista. La opción se recuerda.
#[test]
fn the_terminal_list_can_go_below_as_a_row_of_tabs_and_is_remembered() {
    let _serial = serial();
    let mut h = app(project("tabs-below"));
    for _ in 0..2 {
        h.key_press_modifiers(CMD, Key::T);
        h.run_steps(3);
    }
    let row = |h: &Harness<'_, App>, n: usize| {
        h.get_by_label_contains(&format!("Terminal {n} de 3"))
            .rect()
    };
    // De serie, a la derecha: una debajo de otra.
    assert!(!h.state().tabs_below);
    let (one, two) = (row(&h, 1), row(&h, 2));
    assert_eq!(one.min.x, two.min.x);
    assert!(two.min.y > one.min.y);
    let cols_right = ws(h.state()).focused_cols();
    // Ajustes › General › Lista de terminales: abajo.
    h.key_press_modifiers(CMD, Key::Comma);
    h.run_steps(3);
    // Bajar hasta la sección «Terminal».
    for _ in 0..10 {
        if h.query_by_label("Abajo").is_some() {
            break;
        }
        h.hover_at(egui::pos2(640.0, 400.0));
        h.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: Vec2::new(0.0, -300.0),
            modifiers: egui::Modifiers::NONE,
            phase: egui::TouchPhase::Move,
        });
        h.run_steps(3);
    }
    h.get_by_label("Abajo").click();
    h.run_steps(3);
    h.key_press(Key::Escape);
    h.run_steps(4);
    assert!(h.state().tabs_below);
    let (one, two) = (row(&h, 1), row(&h, 2));
    assert_eq!(one.min.y, two.min.y, "en fila");
    assert!(two.min.x > one.min.x);
    assert!(one.height() <= 30.0, "fila delgada");
    // Se cierra igual que en la lista.
    assert_eq!(h.query_all_by_label_contains("Cerrar «").count(), 3);
    assert!(
        ws(h.state()).focused_cols() > cols_right,
        "la terminal usa el ancho de la lista"
    );
    assert_eq!(
        h.state_mut()
            .db(|s| s.setting("terminal_tabs"))
            .flatten()
            .as_deref(),
        Some("bottom")
    );
    // Se recuerda al volver a abrir Forge.
    let store = Store::in_memory().unwrap();
    store.set_setting("terminal_tabs", "bottom").unwrap();
    let h = app_with(store, Some(project("tabs-below-again")));
    assert!(h.state().tabs_below);
}

/// Abajo, si las pestañas no caben en el panel, vuelve el chip «n/m ▾» con todas: ninguna
/// terminal se queda sin forma de llegar a ella.
#[test]
fn bottom_tabs_that_do_not_fit_keep_the_chip() {
    let _serial = serial();
    let mut h = app(project("tabs-below-narrow"));
    h.state_mut().tabs_below = true;
    // Dos paneles lado a lado y siete terminales en el enfocado.
    h.key_press_modifiers(CMD, Key::D);
    h.run_steps(3);
    for _ in 0..6 {
        h.key_press_modifiers(CMD, Key::T);
        h.run_steps(3);
    }
    h.get_by_label("Terminales de este panel (7)");
    // Las que sí caben siguen en la fila.
    h.get_by_label_contains("Terminal 1 de 7");
}

/// En la búsqueda de la terminal, ⇧Intro va a la coincidencia anterior e Intro a la siguiente.
#[test]
fn shift_enter_goes_back_in_the_terminal_search() {
    let _serial = serial();
    let mut h = app(project("term-search-back"));
    wait_until(&mut h, "shell listo", |a| {
        ws(a).is_quiet(Duration::from_millis(500))
    });
    // Solo la salida dice «42zzq» (lo tecleado lleva la cuenta sin hacer): así se espera a lo
    // que imprimió el shell y la búsqueda tiene exactamente tres coincidencias.
    let command = if cfg!(windows) {
        "echo \"$(6*7)zzq $(6*7)zzq $(6*7)zzq\""
    } else {
        "echo $((6*7))zzq $((6*7))zzq $((6*7))zzq"
    };
    h.event(egui::Event::Text(command.into()));
    h.key_press(Key::Enter);
    let start = Instant::now();
    while ws(h.state()).shell_text().matches("42zzq").count() < 3 {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "tiempo agotado: salida\n{}",
            timed_out(h.state(), 0, Duration::ZERO)
        );
        h.run_steps(2);
        std::thread::sleep(Duration::from_millis(50));
    }
    h.key_press_modifiers(CMD, Key::F);
    h.run_steps(3);
    h.event(egui::Event::Text("42zzq".into()));
    h.run_steps(3);
    // «n de m»: dónde va la búsqueda (el texto de una etiqueta es su valor).
    let at = |h: &Harness<'_, App>| -> (usize, usize) {
        use egui_kittest::kittest::NodeT;
        h.query_all_by_label_contains(" de ")
            .filter_map(|n| n.accesskit_node().value())
            .find_map(|l| {
                let (n, m) = l.split_once(" de ")?;
                Some((n.trim().parse().ok()?, m.trim().parse().ok()?))
            })
            .expect("contador de la búsqueda")
    };
    let (start, total) = at(&h);
    assert_eq!(total, 3);
    assert_eq!(start, total, "empieza por la más reciente");
    h.key_press_modifiers(Modifiers::SHIFT, Key::Enter);
    h.run_steps(3);
    assert_eq!(at(&h), (total - 1, total), "⇧Intro: la anterior");
    h.key_press(Key::Enter);
    h.run_steps(3);
    assert_eq!(at(&h), (total, total), "Intro: la siguiente");
}

/// El autoguardado se elige en Ajustes > General (no en Agentes, donde se coló).
#[test]
fn the_autosave_option_is_in_the_general_settings_tab() {
    let _serial = serial();
    let mut h = app(project("autosave-tab"));
    let ctx = h.ctx.clone();
    super::settings::show_tab(&ctx, super::settings::SettingsTab::General);
    h.state_mut().settings_open = true;
    h.run_steps(4);
    assert!(
        h.query_by_label("Autoguardado").is_some(),
        "General trae el autoguardado"
    );
    super::settings::show_tab(&ctx, super::settings::SettingsTab::Agents);
    h.run_steps(4);
    assert!(
        h.query_by_label("Autoguardado").is_none(),
        "Agentes no lo trae"
    );
}

/// ⌃Tab pasa a la terminal siguiente del panel y ⌃⇧Tab a la anterior (con vuelta al final),
/// sin tocar el proyecto reciente, que va con ⌃⌥Tab.
#[test]
fn ctrl_tab_walks_the_terminals_of_the_panel() {
    let _serial = serial();
    let mut h = app(project("ctrl-tab-terminals"));
    h.run_steps(3);
    let first = ws(h.state()).focused();
    h.key_press_modifiers(CMD, Key::T);
    h.run_steps(3);
    h.key_press_modifiers(CMD, Key::T);
    h.run_steps(3);
    let tabs = ws(h.state()).panel_tabs(first);
    assert_eq!(tabs.len(), 3);
    h.get_by_label_contains("Terminal 1 de 3").click();
    h.run_steps(3);
    assert_eq!(ws(h.state()).focused(), tabs[0]);
    h.key_press_modifiers(Modifiers::CTRL, Key::Tab);
    h.run_steps(3);
    assert_eq!(ws(h.state()).focused(), tabs[1], "⌃Tab: la siguiente");
    h.key_press_modifiers(Modifiers::CTRL | Modifiers::SHIFT, Key::Tab);
    h.run_steps(3);
    assert_eq!(ws(h.state()).focused(), tabs[0], "⌃⇧Tab: la anterior");
    h.key_press_modifiers(Modifiers::CTRL | Modifiers::SHIFT, Key::Tab);
    h.run_steps(3);
    assert_eq!(
        ws(h.state()).focused(),
        tabs[2],
        "da la vuelta al principio"
    );
}

/// Plan #194, fase 1: la barra lateral lista los worktrees y la limpieza pasa por una
/// vista previa (que no toca nada) antes de quitar el worktree fusionado y su rama.
#[test]
fn worktrees_are_listed_and_cleaned_only_after_a_preview() {
    let _serial = serial();
    let dir = project("worktrees");
    let script = "git commit -qm inicio && echo wt/ >> .git/info/exclude \
        && git switch -qc feat/done && echo c > c && git add c && git commit -qm c \
        && git switch -q main && git merge -q --squash feat/done && git commit -qm 'c (#1)' \
        && git worktree add -q wt/done feat/done";
    let ok = std::process::Command::new("sh")
        .args(["-c", script])
        .current_dir(&dir)
        .status()
        .unwrap()
        .success();
    assert!(ok);
    let mut h = app(dir.clone());
    h.get_by_label("Worktrees").click();
    wait_until(&mut h, "la lista", |a| a.worktrees.list.is_some());
    h.run_steps(2);
    h.get_by_label("feat/done");
    h.get_by_label("Vista previa de limpieza").click();
    wait_until(&mut h, "la vista previa", |a| a.worktrees.preview.is_some());
    h.run_steps(2);
    h.get_by_label_contains("quitar y borrar la rama feat/done");
    assert!(
        dir.join("wt/done/c").is_file(),
        "la vista previa no toca nada"
    );
    // Se puede cerrar sin aplicar.
    h.get_by_label("Cerrar").click();
    h.run_steps(2);
    assert!(h.state().worktrees.preview.is_none());
    assert!(h.query_by_label("Aplicar limpieza").is_none());
    h.get_by_label("Vista previa de limpieza").click();
    wait_until(&mut h, "la vista previa otra vez", |a| {
        a.worktrees.preview.is_some()
    });
    h.run_steps(2);
    h.get_by_label("Aplicar limpieza").click();
    wait_until(&mut h, "la limpieza", |a| {
        a.worktrees.applied.is_some() && a.worktrees.loading.is_none()
    });
    assert!(!dir.join("wt/done").exists());
    assert_eq!(forge_core::git::resolve_commit(&dir, "feat/done"), None);
    let _ = std::fs::remove_dir_all(dir);
}

/// Un proyecto cuya carpeta no es un repositorio git: ni Worktrees ni el panel de Git
/// enseñan el stderr de git («fatal: not a git repository…»), sino una línea tranquila.
#[test]
fn a_project_outside_git_shows_a_calm_line_instead_of_git_stderr() {
    let _serial = serial();
    let dir = project("no-repo");
    std::fs::remove_dir_all(dir.join(".git")).unwrap();
    let mut h = app(dir.clone());
    h.get_by_label("Worktrees").click();
    wait_until(&mut h, "la carga de worktrees", |a| {
        a.worktrees.error.is_some()
    });
    h.run_steps(2);
    h.get_by_label_contains("no es un repositorio git");
    assert!(h.query_by_label_contains("fatal").is_none());
    assert!(h.query_by_label_contains("not a git repository").is_none());
    h.key_press_modifiers(CMD_SHIFT, Key::G);
    h.run_steps(2);
    wait_until(&mut h, "el estado de git", |a| ws(a).git.error.is_some());
    h.run_steps(2);
    assert!(h.query_by_label_contains("fatal").is_none());
    assert!(h.query_by_label_contains("not a git repository").is_none());
    let _ = std::fs::remove_dir_all(dir);
}

/// Plan #194, fase 2: un worktree de `forge worktree new` cuya rama ya está fusionada: Forge
/// propone limpiarlo y el clic lleva a la vista previa, que no borra nada.
#[test]
fn forge_offers_to_clean_a_registered_worktree_once_merged() {
    let _serial = serial();
    let dir = project("wt-offer");
    let sh = |cwd: &Path, script: &str| {
        let ok = std::process::Command::new("sh")
            .args(["-c", script])
            .current_dir(cwd)
            .status()
            .unwrap()
            .success();
        assert!(ok, "{script}");
    };
    sh(
        &dir,
        "git commit -qm inicio && echo .forge-wt/ >> .git/info/exclude",
    );
    let root = dir.join(".forge-wt");
    let who = forge_core::worktrees::Record {
        session: Some("999999:1".into()),
        ..Default::default()
    };
    let wt = forge_core::worktrees::create(&dir, "feat/done", None, &root, who).unwrap();
    sh(&wt, "echo c > c && git add c && git commit -qm c");
    sh(
        &dir,
        "git merge -q --squash feat/done && git commit -qm 'c (#1)'",
    );
    let mut h = app(dir.clone());
    h.run_steps(2);
    h.state_mut().worktrees.root = Some(root);
    h.state_mut().worktrees.offer_checked = None;
    wait_until(&mut h, "la propuesta", |a| !a.worktrees.offer.is_empty());
    h.run_steps(2);
    h.get_by_label_contains("Forge propone limpiar: feat/done")
        .click();
    wait_until(&mut h, "la vista previa", |a| a.worktrees.preview.is_some());
    h.run_steps(2);
    h.get_by_label_contains("quitar y borrar la rama feat/done");
    assert!(wt.join("c").is_file(), "proponer no borra nada");
    let _ = std::fs::remove_dir_all(dir);
}

/// Plan #202, fases 2 a 4: cada terminal de agente es una fila bajo su proyecto, con lo que
/// hace ahora (de los hooks), los archivos que se pisan con otra, sus subagentes desplegables
/// (los terminados hace rato ya no salen) y un agente sin hooks que no inventa nada. Un clic
/// lleva a su terminal.
#[test]
fn agent_rows_sit_under_their_project_with_live_state_and_go_to_their_terminal() {
    let _serial = serial();
    let dir = project("agent-rows");
    std::fs::write(
        dir.join(".forge/agents.toml"),
        "[[agents]]\nid = \"fake\"\nname = \"Claude Code\"\ncommand = \"sleep 60\"\n\
         [[agents]]\nid = \"fake2\"\nname = \"Codex\"\ncommand = \"sleep 60\"\n\
         [[agents]]\nid = \"fake3\"\nname = \"Agente sin hooks\"\ncommand = \"sleep 60\"\n",
    )
    .unwrap();
    let mut h = app(dir.clone());
    // La detección cambia la altura de la barra al terminar: primero, que termine.
    wait_until(&mut h, "detección de agentes", |a| {
        !a.detecting.load(std::sync::atomic::Ordering::SeqCst)
    });
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    for id in ["fake", "fake2", "fake3"] {
        h.state_mut()
            .apply(&ctx, UiCmd::AgentClick(id.into(), false), area);
        h.run_steps(2);
    }
    let (claude, codex) = (
        ws(h.state()).agent_panels("fake")[0],
        ws(h.state()).agent_panels("fake2")[0],
    );
    let sid = |p| forge_core::store::session_id_for_panel(std::process::id(), p);
    let now = forge_core::store::now();
    {
        use forge_core::activity::Event;
        let store = h.state().store.as_ref().unwrap();
        let file = dir.join("main.ts").to_string_lossy().into_owned();
        let at = |session: &str, e: Event, ago: i64| {
            store
                .record_activity(&dir, session, &e, Some(&dir), now - ago)
                .unwrap()
        };
        let ev = |kind: &str, id: &str, tool: Option<&str>, target: Option<&str>| Event {
            kind: kind.into(),
            agent_id: id.into(),
            tool: tool.map(str::to_string),
            target: target.map(str::to_string),
            origin: Some("Claude Code".into()),
            ..Default::default()
        };
        let a = sid(claude);
        at(&a, ev("tool", "", Some("Edit"), Some(&file)), 300);
        at(&a, ev("tool", "", Some("Bash"), Some("npm run build")), 250);
        let named = |name: &str, e: Event| Event {
            name: Some(name.into()),
            ..e
        };
        at(
            &a,
            named("explorer: find the login", ev("start", "a1", None, None)),
            120,
        );
        at(
            &a,
            ev("tool", "a1", Some("Bash"), Some("cargo test -p x")),
            100,
        );
        at(
            &a,
            named("reviewer: run the suite", ev("start", "a2", None, None)),
            200,
        );
        let done = Event {
            result: Some("All 12 tests pass".into()),
            ..ev("stop", "a2", None, None)
        };
        at(&a, done, 30);
        // Uno que terminó hace más de lo que se enseña un ✓: ya no sale su resultado.
        at(
            &a,
            named("old: long ago", ev("start", "a3", None, None)),
            3000,
        );
        let old = Event {
            result: Some("resultado viejo".into()),
            ..ev("stop", "a3", None, None)
        };
        at(&a, old, forge_core::live::DONE_SHOWN + 10);
        let b = Event {
            origin: Some("Codex".into()),
            ..ev("tool", "", Some("Edit"), Some(&file))
        };
        at(&sid(codex), b, 60);
    }
    h.state_mut().agent_rows.refresh();
    h.run_steps(3);
    let name = dir.file_name().unwrap().to_string_lossy().into_owned();
    let card = h.get_by_label(&name).rect();
    // Una línea por agente: lo que hace ahora es su texto.
    let row = h.get_by_label("Codex · editando main.ts").rect();
    assert!(row.min.y > card.min.y, "la fila va bajo su proyecto");
    h.get_by_label("Claude Code · corriendo npm run build");
    assert_eq!(
        h.query_all_by_label_contains("⚠ se pisa en main.ts")
            .count(),
        2,
        "las dos terminales que editan main.ts"
    );
    // Sin hooks no inventa qué hace: su nombre, o lo estimado por su terminal marcado con «~»
    // (según lo que haya escrito ya: depende del ritmo de la máquina).
    h.get_by(|n| {
        n.label()
            .is_some_and(|l| l == "Agente sin hooks" || l.starts_with("Agente sin hooks · ~"))
    });
    // Subagentes plegados de serie; al desplegar, cada uno con su estado.
    assert!(h.query_by_label("explorer: find the login").is_none());
    h.get_by_label_contains("2 subagentes (1 trabajando)")
        .click();
    h.run_steps(3);
    assert!(h.state().agent_rows.open_subs.contains(&sid(claude)));
    // Uno por línea; lo que hace cada uno va en su aviso, no en otra línea.
    h.get_by_label("explorer: find the login");
    h.get_by_label("reviewer: run the suite");
    assert!(h.query_by_label("corriendo cargo test -p x").is_none());
    assert!(
        h.query_by_label_contains("resultado viejo").is_none(),
        "lo terminado hace rato caduca"
    );
    // Un clic en la fila lleva a su terminal.
    h.state_mut().apply(&ctx, UiCmd::GoToPanel(claude), area);
    h.run_steps(2);
    h.get_by_label("Codex · editando main.ts").click();
    h.run_steps(3);
    assert_eq!(ws(h.state()).focused(), codex);
    // El aviso de que se pisa es parte del bloque de su fila: también lleva a su terminal (el
    // primero es el de Claude Code, su primera fila).
    h.query_all_by_label_contains("⚠ se pisa en main.ts")
        .next()
        .unwrap()
        .click();
    h.run_steps(3);
    assert_eq!(ws(h.state()).focused(), claude);
    let _ = std::fs::remove_dir_all(dir);
}

/// Un clic en cualquier línea de la fila de un agente (no solo en su nombre) lleva a su
/// terminal: el dueño pulsó la línea de estado esperando abrirla.
#[test]
fn clicking_an_agent_rows_status_line_goes_to_its_terminal() {
    let _serial = serial();
    let dir = project("agent-row-click");
    std::fs::write(
        dir.join(".forge/agents.toml"),
        "[[agents]]\nid = \"fake\"\nname = \"Claude Code\"\ncommand = \"sleep 60\"\n\
         [[agents]]\nid = \"fake2\"\nname = \"Codex\"\ncommand = \"sleep 60\"\n",
    )
    .unwrap();
    let mut h = app(dir.clone());
    wait_until(&mut h, "detección de agentes", |a| {
        !a.detecting.load(std::sync::atomic::Ordering::SeqCst)
    });
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    for id in ["fake", "fake2"] {
        h.state_mut()
            .apply(&ctx, UiCmd::AgentClick(id.into(), false), area);
        h.run_steps(2);
    }
    let (claude, codex) = (
        ws(h.state()).agent_panels("fake")[0],
        ws(h.state()).agent_panels("fake2")[0],
    );
    let now = forge_core::store::now();
    {
        let store = h.state().store.as_ref().unwrap();
        let e = forge_core::activity::Event {
            kind: "tool".into(),
            tool: Some("Bash".into()),
            target: Some("npm run build".into()),
            origin: Some("Claude Code".into()),
            ..Default::default()
        };
        let session = forge_core::store::session_id_for_panel(std::process::id(), claude);
        store
            .record_activity(&dir, &session, &e, Some(&dir), now - 5)
            .unwrap();
    }
    h.state_mut().agent_rows.refresh();
    h.state_mut().apply(&ctx, UiCmd::GoToPanel(codex), area);
    h.run_steps(3);
    assert_eq!(ws(h.state()).focused(), codex);
    h.get_by_label("Claude Code · corriendo npm run build")
        .click();
    h.run_steps(3);
    assert_eq!(
        ws(h.state()).focused(),
        claude,
        "la línea de estado lleva a su terminal"
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// La fila de un agente de otro proyecto (no el activo) también lleva a su terminal: primero
/// entra en ese proyecto, como un clic en su tarjeta, y luego enfoca el panel.
#[test]
fn clicking_an_agent_row_of_another_project_switches_to_it() {
    let _serial = serial();
    let (a, b) = (project("agent-row-other-a"), project("agent-row-other-b"));
    std::fs::write(
        b.join(".forge/agents.toml"),
        "[[agents]]\nid = \"fake\"\nname = \"Claude Code\"\ncommand = \"sleep 60\"\n\
         [[agents]]\nid = \"fake2\"\nname = \"Codex\"\ncommand = \"sleep 60\"\n",
    )
    .unwrap();
    let store = Store::in_memory().unwrap();
    for p in [&a, &b] {
        store
            .touch(p, p.file_name().unwrap().to_str().unwrap())
            .unwrap();
    }
    store.set_setting("active", &b.to_string_lossy()).unwrap();
    let mut h = app_with(store, None);
    wait_until(&mut h, "detección de agentes", |a| {
        !a.detecting.load(std::sync::atomic::Ordering::SeqCst)
    });
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    let ib = h
        .state()
        .workspaces
        .iter()
        .position(|w| w.project.path == b)
        .unwrap();
    let ia = 1 - ib;
    assert_eq!(h.state().active, Some(ib));
    // Dos agentes en B; el enfocado al salir es Codex.
    for id in ["fake", "fake2"] {
        h.state_mut()
            .apply(&ctx, UiCmd::AgentClick(id.into(), false), area);
        h.run_steps(2);
    }
    let (claude, codex) = (
        h.state().workspaces[ib].agent_panels("fake")[0],
        h.state().workspaces[ib].agent_panels("fake2")[0],
    );
    {
        let store = h.state().store.as_ref().unwrap();
        let e = forge_core::activity::Event {
            kind: "tool".into(),
            tool: Some("Bash".into()),
            target: Some("npm run build".into()),
            origin: Some("Claude Code".into()),
            ..Default::default()
        };
        let session = forge_core::store::session_id_for_panel(std::process::id(), claude);
        store
            .record_activity(&b, &session, &e, Some(&b), forge_core::store::now() - 5)
            .unwrap();
    }
    h.state_mut().apply(&ctx, UiCmd::GoToPanel(codex), area);
    h.run_steps(3);
    assert_eq!(h.state().workspaces[ib].focused(), codex);
    // Ahora el activo es A; la fila de Claude Code sigue bajo la tarjeta de B.
    h.state_mut().apply(&ctx, UiCmd::Activate(ia), area);
    h.state_mut().agent_rows.refresh();
    h.run_steps(3);
    assert_eq!(h.state().active, Some(ia));
    h.get_by_label("Claude Code · corriendo npm run build")
        .click();
    h.run_steps(3);
    assert_eq!(
        h.state().active,
        Some(ib),
        "entra en el proyecto de la fila"
    );
    assert_eq!(
        h.state().workspaces[ib].focused(),
        claude,
        "y enfoca la terminal de ese agente"
    );
    for p in [a, b] {
        let _ = std::fs::remove_dir_all(p);
    }
}

/// El «+» de la barra lateral abre el diálogo «Nuevo agente» (como «Create worktree» de
/// Orca): con un nombre de rama nueva crea el worktree, lo registra y abre ahí el agente.
#[test]
fn the_new_agent_dialog_opens_an_agent_in_a_new_worktree() {
    let _serial = serial();
    let (dir, root) = parallel_plan("new-agent");
    let mut h = app(dir.clone());
    h.state_mut().worktrees.root = Some(root.clone());
    // Solo el de la prueba: los agentes instalados de verdad en esta máquina no cuentan.
    for a in ws_mut(h.state_mut()).project.agents.iter_mut() {
        a.enabled = a.id == "fake";
    }
    wait_until(&mut h, "detección de agentes", |a| {
        !a.detecting.load(std::sync::atomic::Ordering::SeqCst)
    });
    let fake = if cfg!(windows) { "Write-Host" } else { "echo" };
    h.state().agents.lock().unwrap().insert(
        fake.into(),
        forge_core::agents::Detection {
            path: Some(format!("/bin/{fake}").into()),
            version: None,
        },
    );
    h.run_steps(2);
    // Ni «Planes» (ya está arriba) ni la lista plegable de agentes en la tarjeta.
    assert_eq!(h.query_all_by_label("Planes").count(), 0);
    h.get_by_label("Nuevo agente").click();
    h.run_steps(3);
    assert!(h.state().new_agent.is_some(), "el + abre el diálogo");
    assert_eq!(
        h.state().new_agent.as_ref().unwrap().agent.as_deref(),
        Some("fake"),
        "el agente instalado viene elegido"
    );
    h.get_by_label("Nuevo worktree").click();
    h.run_steps(2);
    h.get_by_label("Nombre").click();
    h.run_steps(2);
    let field = h.get_by(|n| n.placeholder().is_some_and(|p| p.starts_with("feat/")));
    field.focus();
    field.type_text("feat/dialogo");
    h.run_steps(2);
    h.get_by_label_contains("Crear y abrir agente").click();
    wait_until(&mut h, "el agente se abre", |a| {
        ws(a).agent_panels("fake").len() == 1
    });
    assert!(h.state().new_agent.is_none(), "sin «Crear más» se cierra");
    let records = forge_core::worktrees::records(&dir, &root);
    assert_eq!(records.len(), 1, "worktree registrado");
    assert_eq!(records[0].branch, "feat/dialogo");
    assert_eq!(records[0].origin.as_deref(), Some("Agente de prueba"));
    let _ = std::fs::remove_dir_all(dir);
}

/// ⌘↩ crea desde el diálogo (en el proyecto, sesión nueva) y no maximiza la terminal de
/// detrás: con el diálogo abierto los atajos de la ventana no actúan.
#[test]
fn cmd_enter_creates_from_the_new_agent_dialog_and_nothing_behind_it() {
    let _serial = serial();
    let (dir, root) = parallel_plan("new-agent-enter");
    let mut h = app(dir.clone());
    h.state_mut().worktrees.root = Some(root);
    for a in ws_mut(h.state_mut()).project.agents.iter_mut() {
        a.enabled = a.id == "fake";
    }
    wait_until(&mut h, "detección de agentes", |a| {
        !a.detecting.load(std::sync::atomic::Ordering::SeqCst)
    });
    let fake = if cfg!(windows) { "Write-Host" } else { "echo" };
    h.state().agents.lock().unwrap().insert(
        fake.into(),
        forge_core::agents::Detection {
            path: Some(format!("/bin/{fake}").into()),
            version: None,
        },
    );
    h.run_steps(2);
    h.get_by_label("Nuevo agente").click();
    h.run_steps(3);
    h.key_press_modifiers(CMD, egui::Key::Enter);
    wait_until(&mut h, "el agente se abre", |a| {
        ws(a).agent_panels("fake").len() == 1
    });
    assert!(h.state().new_agent.is_none());
    assert!(ws(h.state()).maximized().is_none(), "⌘↩ no maximiza detrás");
    let _ = std::fs::remove_dir_all(dir);
}

/// Esc cierra el diálogo sin crear nada.
#[test]
fn escape_closes_the_new_agent_dialog_without_side_effects() {
    let _serial = serial();
    let (dir, root) = parallel_plan("new-agent-esc");
    let mut h = app(dir.clone());
    h.state_mut().worktrees.root = Some(root.clone());
    wait_until(&mut h, "detección de agentes", |a| {
        !a.detecting.load(std::sync::atomic::Ordering::SeqCst)
    });
    h.run_steps(2);
    let panels = ws(h.state()).panel_count();
    h.get_by_label("Nuevo agente").click();
    h.run_steps(3);
    assert!(h.state().new_agent.is_some());
    h.key_press(egui::Key::Escape);
    h.run_steps(3);
    assert!(h.state().new_agent.is_none(), "Esc lo cierra");
    assert_eq!(ws(h.state()).panel_count(), panels, "no abre nada");
    assert!(forge_core::worktrees::records(&dir, &root).is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

/// Un plan con fases para lanzar en paralelo, en un repositorio con un commit y su carpeta
/// de worktrees dentro (ignorada): todo se borra con el repositorio al terminar.
fn parallel_plan(name: &str) -> (PathBuf, PathBuf) {
    let dir = project(name);
    let echo = if cfg!(windows) { "Write-Host" } else { "echo" };
    std::fs::write(
        dir.join(".forge/agents.toml"),
        format!(
            "[[agents]]\nid = \"fake\"\nname = \"Agente de prueba\"\ncommand = \"{echo} fase:\"\n"
        ),
    )
    .unwrap();
    let ok = std::process::Command::new("sh")
        .args([
            "-c",
            "git add -A && git commit -qm inicio && echo .forge-wt/ >> .git/info/exclude",
        ])
        .current_dir(&dir)
        .status()
        .unwrap()
        .success();
    assert!(ok);
    let root = dir.join(".forge-wt");
    (dir, root)
}

/// Plan #194, fase 4: «Lanzar fases en paralelo» desde el panel de planes abre un agente por
/// fase, cada uno en su worktree (registrado con quién lo pidió, la fase y su terminal), con
/// el mensaje de su fase, y deja cada fase en curso con su rama. Avisa (sin bloquear) de las
/// fases que nombran los mismos archivos, y dice por qué una fase sin rama no puede ir.
#[test]
fn the_plans_panel_launches_phases_in_parallel_each_in_its_own_worktree() {
    use forge_core::ideas::{Phase, Task};
    let _serial = serial();
    let (dir, root) = parallel_plan("parallel");
    let mut h = app(dir.clone());
    h.state_mut().worktrees.root = Some(root.clone());
    // Tras la detección de fondo (si no, pisa lo simulado con «no instalado»).
    wait_until(&mut h, "detección de agentes", |a| {
        !a.detecting.load(std::sync::atomic::Ordering::SeqCst)
    });
    let fake = if cfg!(windows) { "Write-Host" } else { "echo" };
    for program in [fake, "gemini"] {
        h.state().agents.lock().unwrap().insert(
            program.into(),
            forge_core::agents::Detection {
                path: Some(format!("/bin/{program}").into()),
                version: None,
            },
        );
    }
    wait_until(&mut h, "shell listo", |a| {
        ws(a).is_quiet(Duration::from_millis(500))
    });
    let phase = |title: &str, branch: Option<&str>, task: &str| Phase {
        title: title.into(),
        branch: branch.map(String::from),
        tasks: vec![Task {
            text: task.into(),
            done: false,
        }],
        ..Default::default()
    };
    let plan = h
        .state_mut()
        .db(|s| {
            s.add_plan(
                Some(&dir),
                "Recibos",
                "",
                &[
                    phase("Webhook", Some("feat/webhook"), "Recibir en src/hook.rs"),
                    phase("Panel", Some("feat/panel"), "Mostrar lo de src/hook.rs"),
                    phase("Docs", None, "Escribir la guía"),
                ],
                "x",
            )
        })
        .unwrap();
    h.key_press_modifiers(CMD_SHIFT, Key::I);
    wait_until(&mut h, "plan cargado", |a| !ws(a).ideas.items.is_empty());
    h.run_steps(3);
    h.get_by_label_contains("Lanzar fases en paralelo").click();
    h.run_steps(3);
    // La fase sin rama no se puede elegir y dice por qué; las otras dos, elegidas de entrada.
    h.get_by_label_contains("La fase 3 no tiene rama");
    h.get_by_label_contains("Las fases 1 y 2 nombran los mismos archivos (src/hook.rs)");
    // Un agente sin mensaje inicial lo dice en vez de no aparecer sin más.
    h.get_by_label_contains("Gemini CLI no admite empezar con un mensaje");
    h.get_by_label_contains("Lanzar con Agente de prueba")
        .click();
    wait_until(&mut h, "un agente por fase", |a| ws(a).panel_count() == 3);

    let records = forge_core::worktrees::records(&dir, &root);
    let branches: Vec<&str> = records.iter().map(|r| r.branch.as_str()).collect();
    assert_eq!(branches, ["feat/panel", "feat/webhook"]);
    let sessions: Vec<String> = ws(h.state()).sessions().collect();
    for (r, n) in records.iter().zip([2, 1]) {
        assert!(r.path.join("main.ts").is_file(), "worktree de {}", r.branch);
        assert_eq!(r.origin.as_deref(), Some("Agente de prueba"));
        assert_eq!(r.phase, Some(format!("plan #{plan}, fase {n}")));
        let session = r.session.as_deref().unwrap();
        assert!(sessions.iter().any(|s| s == session), "{session}");
    }
    // Cada terminal, en su worktree.
    wait_until(&mut h, "cada terminal en su worktree", |a| {
        let cwds: Vec<PathBuf> = ws(a)
            .state()
            .panels
            .values()
            .filter(|p| p.agent.as_deref() == Some("fake"))
            .map(|p| forge_core::canonical(&p.cwd))
            .collect();
        records
            .iter()
            .all(|r| cwds.contains(&forge_core::canonical(&r.path)))
    });
    // Cada agente recibió el mensaje de su fase. Sin espacios (la terminal parte las líneas) y
    // sin comillas: en Windows el agente falso es un cmdlet (Write-Host), que muestra las `"`
    // escapadas para un ejecutable (`\"`, ver `quote` en agents.rs); un agente de verdad las
    // recibe bien.
    let start = Instant::now();
    loop {
        let text: String = ws(h.state())
            .shell_text()
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        if text.contains("Goal:Webhook") && text.contains("Goal:Panel") {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "tiempo agotado: el mensaje de cada fase\n{}",
            timed_out(h.state(), 0, Duration::ZERO)
        );
        h.run_steps(2);
        std::thread::sleep(Duration::from_millis(50));
    }
    let idea = h
        .state_mut()
        .db(|s| s.get_idea(Some(&dir), plan))
        .flatten()
        .unwrap();
    for (n, branch) in [(0, "feat/webhook"), (1, "feat/panel")] {
        assert_eq!(idea.phases[n].status, "doing");
        assert_eq!(idea.phases[n].branch.as_deref(), Some(branch));
        assert_eq!(idea.phases[n].worked_by.as_deref(), Some("fake"));
    }
    assert_eq!(
        idea.phases[2].status, "pending",
        "la fase sin rama no se toca"
    );
    drop(h); // cierra las terminales antes de borrar sus carpetas
    let _ = std::fs::remove_dir_all(dir);
}

/// Lo que no se puede lanzar se dice y no crea nada: una fase sin rama, y un agente que no
/// admite empezar con un mensaje (no recibiría su fase).
#[test]
fn launching_in_parallel_refuses_a_phase_without_a_branch_or_an_agent_without_a_prompt() {
    use forge_core::ideas::Phase;
    let _serial = serial();
    let (dir, root) = parallel_plan("parallel-refused");
    let mut h = app(dir.clone());
    h.state_mut().worktrees.root = Some(root.clone());
    let mut uno = Phase::new("Uno");
    uno.branch = Some("feat/uno".into());
    let mut dos = Phase::new("Dos");
    let plan = h
        .state_mut()
        .db(|s| s.add_plan(Some(&dir), "P", "", &[uno.clone(), dos.clone()], "x"))
        .unwrap();
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    h.state_mut().apply(
        &ctx,
        UiCmd::LaunchParallel(plan, vec![0, 1], "fake".into()),
        area,
    );
    let error = h.state_mut().error.take().unwrap_or_default();
    assert!(error.contains("La fase 2 no tiene rama"), "{error}");

    dos.branch = Some("feat/dos".into());
    let plan = h
        .state_mut()
        .db(|s| s.add_plan(Some(&dir), "Q", "", &[uno, dos], "x"))
        .unwrap();
    h.state_mut().apply(
        &ctx,
        UiCmd::LaunchParallel(plan, vec![0, 1], "gemini".into()),
        area,
    );
    let error = h.state_mut().error.take().unwrap_or_default();
    assert!(
        error.contains("Gemini CLI no admite empezar con un mensaje"),
        "{error}"
    );
    assert!(forge_core::worktrees::records(&dir, &root).is_empty());
    assert!(!root.exists(), "no se creó ningún worktree");
    assert_eq!(ws(h.state()).panel_count(), 1);
    let idea = h
        .state_mut()
        .db(|s| s.get_idea(Some(&dir), plan))
        .flatten()
        .unwrap();
    assert!(idea.phases.iter().all(|p| p.status == "pending"));

    // Una fase cuyo worktree no se puede crear (su rama ya está fuera, en la carpeta del
    // proyecto) falla sola: se dice, la otra arranca y la fallida queda elegida para reintentar.
    let mut otra = Phase::new("Otra");
    otra.branch = Some("feat/otra".into());
    let mut principal = Phase::new("Principal");
    principal.branch = Some("main".into());
    let plan = h
        .state_mut()
        .db(|s| s.add_plan(Some(&dir), "R", "", &[otra, principal], "x"))
        .unwrap();
    wait_until(&mut h, "shell listo", |a| {
        ws(a).is_quiet(Duration::from_millis(500))
    });
    h.state_mut().apply(
        &ctx,
        UiCmd::LaunchParallel(plan, vec![0, 1], "fake".into()),
        area,
    );
    let error = h.state_mut().error.take().unwrap_or_default();
    assert!(error.contains("Fase 2 (main)"), "{error}");
    assert_eq!(ws(h.state()).panel_count(), 2, "la fase 1 sí arranca");
    let records = forge_core::worktrees::records(&dir, &root);
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].branch, "feat/otra");
    let idea = h
        .state_mut()
        .db(|s| s.get_idea(Some(&dir), plan))
        .flatten()
        .unwrap();
    assert_eq!(idea.phases[0].status, "doing");
    assert_eq!(idea.phases[1].status, "pending");
    assert_eq!(
        ws(h.state()).ideas.parallel,
        Some((plan, [1].into_iter().collect()))
    );
    drop(h);
    let _ = std::fs::remove_dir_all(dir);
}

/// Plan #84, fase 2: un proyecto con Claude Code y Codex «instalados» (comandos que solo
/// escriben, para no abrir agentes de verdad) y una fase terminada que hizo Claude Code.
/// Devuelve el arnés con el panel de planes abierto y el plan cargado.
fn finished_phase(name: &str, agents: &[&str], setup: impl FnOnce(&App)) -> Harness<'static, App> {
    use forge_core::ideas::{Phase, Task};
    let dir = project(name);
    with_branch(&dir, "feat/webhook");
    let echo = if cfg!(windows) { "Write-Host" } else { "echo" };
    let toml: String = agents
        .iter()
        .map(|id| format!("[[agents]]\nid = \"{id}\"\ncommand = \"{echo} {id}:\"\n"))
        .collect();
    std::fs::write(dir.join(".forge/agents.toml"), toml).unwrap();
    let mut h = app(dir);
    // Solo los de la prueba: los agentes instalados de verdad en esta máquina no cuentan.
    for a in ws_mut(h.state_mut()).project.agents.iter_mut() {
        a.enabled = agents.contains(&a.id.as_str());
    }
    // Instalados (simulados) tras la detección de fondo, que si no los pisa.
    wait_until(&mut h, "detección de agentes", |a| {
        !a.detecting.load(std::sync::atomic::Ordering::SeqCst)
    });
    h.state().agents.lock().unwrap().insert(
        echo.into(),
        forge_core::agents::Detection {
            path: Some(format!("/bin/{echo}").into()),
            version: None,
        },
    );
    wait_until(&mut h, "shell listo", |a| {
        ws(a).is_quiet(Duration::from_millis(500))
    });
    let path = ws(h.state()).project.path.clone();
    let mut phase = Phase::new("Webhook");
    phase.branch = Some("feat/webhook".into());
    phase.status = "doing".into();
    phase.worked_by = Some("claude-code".into());
    phase.tasks = vec![Task {
        text: "Reintentos".into(),
        done: true,
    }];
    h.state_mut()
        .db(|s| s.add_plan(Some(&path), "Recibos", "", &[phase], "claude-code"))
        .unwrap();
    setup(h.state());
    ws_mut(h.state_mut()).ideas.dirty = true;
    ws_mut(h.state_mut()).ideas.open = true;
    wait_until(&mut h, "plan cargado", |a| !ws(a).ideas.items.is_empty());
    h.run_steps(3);
    h
}

/// Al terminar una fase Forge ofrece «Revisar con <revisor de otra empresa>», pero sin pulsar
/// no se abre nada ni se anota ninguna revisión. Al pulsar, se abre la terminal de solo
/// lectura del revisor (Codex, no Claude Code que la hizo) con el brief de la fase.
#[test]
fn a_finished_phase_offers_a_cross_review_that_only_starts_when_clicked() {
    let _serial = serial();
    let mut h = finished_phase("offer-click", &["claude", "codex"], |_| {});
    assert!(
        h.query_by_label_contains("Revisar con Codex").is_some(),
        "se ofrece el revisor de otra empresa"
    );
    assert_eq!(
        manual_review_buttons(&h),
        0,
        "con la oferta, un solo botón de revisar (cambiar revisor va en la oferta)"
    );
    // Sin pulsar: nada se abre ni se escribe.
    h.run_steps(10);
    assert_eq!(ws(h.state()).panel_count(), 1, "no se abre ningún revisor");
    assert!(ws(h.state()).ideas.runs.is_empty(), "no se anota revisión");
    h.get_by_label_contains("Revisar con Codex").click();
    wait_until(&mut h, "el revisor se abre", |a| ws(a).panel_count() == 2);
    let launched = &ws(h.state()).review_launches;
    assert_eq!(launched.len(), 1);
    let (agent, command) = &launched[0];
    assert_eq!(agent, "codex", "revisa el de otra empresa");
    assert_eq!(
        ws(h.state()).review_panel_count(),
        1,
        "terminal de solo lectura"
    );
    // Una línea del brief sin comillas (en Windows se escapan distinto).
    assert!(command.contains("review_comment_add (plan="), "{command}");
    assert!(command.contains("[bug/high]"), "{command}");
}

/// Descartar la oferta la oculta en esa fase, y se recuerda.
#[test]
fn a_dismissed_cross_review_offer_stays_hidden() {
    let _serial = serial();
    let mut h = finished_phase("offer-dismiss", &["claude", "codex"], |_| {});
    h.get_by_label("Descartar la oferta de revisión").click();
    h.run_steps(3);
    ws_mut(h.state_mut()).ideas.dirty = true;
    wait_until(&mut h, "se relee", |a| !ws(a).ideas.dirty);
    h.run_steps(3);
    assert!(h.query_by_label_contains("Revisar con Codex").is_none());
    assert_eq!(manual_review_buttons(&h), 1, "sin oferta vuelve «Revisar»");
    let path = ws(h.state()).project.path.clone();
    let store = h.state().store.as_ref().unwrap();
    assert_eq!(forge_core::cross_review::dismissed(store, &path).len(), 1);
    assert_eq!(ws(h.state()).panel_count(), 1, "no se abre nada");
}

/// Con «No ofrecer nunca» no aparece la oferta, pero «Revisar» sigue como siempre.
#[test]
fn with_offers_off_only_the_manual_review_button_remains() {
    let _serial = serial();
    let h = finished_phase("offer-never", &["claude", "codex"], |a| {
        let path = ws(a).project.path.clone();
        forge_core::cross_review::set_offers(a.store.as_ref().unwrap(), &path, false).unwrap();
    });
    assert!(h.query_by_label_contains("Revisar con Codex").is_none());
    assert_eq!(manual_review_buttons(&h), 1, "«Revisar» sigue");
}

/// Los botones pequeños «Revisar» (el menú para elegir revisor) visibles.
fn manual_review_buttons(h: &Harness<'static, App>) -> usize {
    let label = format!("{} Revisar", crate::theme::icon::MAGNIFYING_GLASS);
    h.query_all_by_label(&label).count()
}

/// Si el revisor que tocaría (Gemini CLI, de otra empresa) no admite un mensaje inicial, se
/// ofrece otro y se dice por qué.
#[test]
fn a_reviewer_without_an_initial_message_is_not_offered_first() {
    let _serial = serial();
    let h = finished_phase("offer-no-prompt", &["claude", "gemini"], |_| {});
    assert!(h.query_by_label_contains("Revisar con Gemini").is_none());
    assert!(
        h.query_by_label_contains("Revisar con Claude Code")
            .is_some()
    );
    assert!(
        h.query_by_label_contains("Gemini CLI no admite empezar con un mensaje")
            .is_some(),
        "se dice en texto"
    );
}

/// «Revisión de otra marca» se elige en Ajustes > Este proyecto (no en General) y se guarda.
#[test]
fn the_cross_review_setting_is_in_the_project_settings_tab() {
    let _serial = serial();
    let mut h = app(project("offer-setting"));
    let ctx = h.ctx.clone();
    super::settings::show_tab(&ctx, super::settings::SettingsTab::General);
    h.state_mut().settings_open = true;
    h.run_steps(4);
    assert!(
        h.query_by_label("Revisión de otra marca").is_none(),
        "General no lo trae"
    );
    super::settings::show_tab(&ctx, super::settings::SettingsTab::Project);
    h.run_steps(4);
    assert!(
        h.query_by_label("Revisión de otra marca").is_some(),
        "Este proyecto lo trae"
    );
    // Sin revisiones medidas, el resumen lo dice (plan #84, fase 3).
    assert!(
        h.query_by_label("Aún no hay revisiones medidas").is_some(),
        "el resumen sin datos"
    );
    wait_until(&mut h, "detección de agentes", |a| {
        !a.detecting.load(std::sync::atomic::Ordering::SeqCst)
    });
    h.get_by_label("No ofrecer nunca").click();
    h.run_steps(3);
    let path = ws(h.state()).project.path.clone();
    let store = h.state().store.as_ref().unwrap();
    assert!(!forge_core::cross_review::offers_enabled(store, &path));
}

/// Plan #84, fase 3: la revisión que abre «Revisar con Codex» anota quién hizo la fase; cada
/// hallazgo lleva revisor, autor y gravedad; el dueño lo marca como descartado desde la fase y
/// el resumen por pareja de Ajustes > Este proyecto lo cuenta.
#[test]
fn a_dismissed_finding_counts_in_the_review_summary_of_its_pair() {
    use forge_core::ideas::NewComment;
    use forge_core::review_stats::{Outcome, Severity};
    let _serial = serial();
    let mut h = finished_phase("measure", &["claude", "codex"], |_| {});
    h.get_by_label_contains("Revisar con Codex").click();
    wait_until(&mut h, "el revisor se abre", |a| ws(a).panel_count() == 2);
    let path = ws(h.state()).project.path.clone();
    let plan = ws(h.state()).ideas.items[0].id;
    // Codex deja un hallazgo por MCP (su cliente se llama así).
    h.state_mut()
        .db(|s| {
            s.add_review_comment(
                Some(&path),
                plan,
                0,
                NewComment {
                    text: "[bug/high] Se cobra dos veces",
                    file: None,
                    line: None,
                },
                "codex-mcp-client",
            )
        })
        .unwrap();
    ws_mut(h.state_mut()).ideas.open = true;
    ws_mut(h.state_mut()).ideas.dirty = true;
    wait_until(&mut h, "el hallazgo llega al panel", |a| {
        !ws(a).ideas.comments.is_empty()
    });
    h.run_steps(3);
    let c = ws(h.state()).ideas.comments[0].clone();
    assert_eq!(
        (c.author.as_str(), c.reviewer_agent.as_str(), c.severity),
        ("claude", "codex", Severity::High)
    );
    assert_eq!(c.outcome, Outcome::Pending);
    h.get_by_label("Descartado").click();
    h.run_steps(2);
    ws_mut(h.state_mut()).ideas.dirty = true;
    wait_until(&mut h, "queda descartado", |a| {
        ws(a).ideas.comments[0].outcome == Outcome::Dismissed
    });
    assert_eq!(ws(h.state()).ideas.comments[0].status, "resolved");
    let ctx = h.ctx.clone();
    super::settings::show_tab(&ctx, super::settings::SettingsTab::Project);
    h.state_mut().settings_open = true;
    h.run_steps(4);
    assert!(
        h.query_by_label(
            "Claude Code (Anthropic) → Codex (OpenAI): fallos reales 0 · estilo 0 · descartados 1 · pendientes 0 · acierto 0\u{a0}%"
        )
        .is_some(),
        "el resumen de la pareja"
    );
}

/// Si el revisor no se puede abrir (no está en el proyecto o no admite un mensaje inicial), no
/// se anota una revisión: si no, la oferta desaparecería sin haberse abierto nada.
#[test]
fn a_review_that_cannot_open_is_not_recorded() {
    let _serial = serial();
    let mut h = finished_phase("offer-cannot-open", &["claude", "gemini"], |_| {});
    let plan = ws(h.state()).ideas.items[0].id;
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    for agent in ["gemini", "nadie"] {
        h.state_mut()
            .apply(&ctx, UiCmd::ReviewPhase(plan, 0, agent.into()), area);
    }
    ws_mut(h.state_mut()).ideas.dirty = true;
    wait_until(&mut h, "se relee", |a| !ws(a).ideas.dirty);
    assert!(ws(h.state()).ideas.runs.is_empty(), "no se anota revisión");
    assert_eq!(ws(h.state()).panel_count(), 1);
    assert!(
        h.query_by_label_contains("Revisar con Claude Code")
            .is_some()
    );
}

/// Plan #337, fase 1: desde el panel de memoria se copia el comando MCP con comillas (la
/// carpeta tiene espacios) y se guarda el JSON `mcpServers` para importar en la app de Gemini.
#[test]
fn memory_panel_copies_the_quoted_mcp_command_and_saves_the_json() {
    let _serial = serial();
    let dir = project("mcp con espacios");
    let out = std::env::temp_dir().join(format!("forge-e2e-mcp-json-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&out);
    std::fs::create_dir_all(&out).unwrap();
    let mut h = app(dir.clone());
    h.state_mut().workspaces[0].memory.json_dir = Some(out.clone());
    h.key_press_modifiers(CMD_SHIFT, Key::M);
    h.run_steps(2);

    h.get_by_label_contains("Copiar comando MCP").click();
    h.step();
    let shell = forge_core::mcp_connect::Shell::native();
    let quoted = forge_core::mcp_connect::quote(&dir.to_string_lossy(), shell);
    assert_ne!(quoted, dir.to_string_lossy(), "la ruta lleva comillas");
    let copied = h
        .output()
        .platform_output
        .commands
        .iter()
        .find_map(|c| match c {
            egui::OutputCommand::CopyText(t) => Some(t.clone()),
            _ => None,
        })
        .expect("copia el comando");
    assert!(
        copied.contains(&format!(" mcp --project {quoted}")),
        "{copied}"
    );

    h.get_by_label_contains("Guardar JSON").click();
    h.run_steps(2);
    let id = forge_core::mcp_connect::server_id(&dir);
    let file = out.join(format!("{id}.json"));
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    let args = &json["mcpServers"][&id]["args"];
    assert_eq!(args[0], "mcp");
    assert_eq!(args[2], dir.to_string_lossy().as_ref());
    assert!(
        ws(h.state())
            .memory
            .json_saved
            .as_ref()
            .is_some_and(|r| r.is_ok()),
        "muestra dónde lo guardó"
    );
    let _ = std::fs::remove_dir_all(&out);
}

/// Plan #348: «Mantener el Mac despierto mientras un agente trabaja» va apagado de serie, se
/// elige en Ajustes > General y se recuerda.
#[test]
fn keep_awake_is_off_by_default_and_chosen_in_general_settings() {
    let _serial = serial();
    let h = app_with(Store::in_memory().unwrap(), Some(project("awake-off")));
    assert!(!h.state().keep_awake_on, "apagado de serie");
    let mut h = app(project("awake-setting"));
    let ctx = h.ctx.clone();
    super::settings::show_tab(&ctx, super::settings::SettingsTab::General);
    h.state_mut().settings_open = true;
    h.run_steps(4);
    h.get_by_label_contains("despierto mientras un agente trabaja")
        .click();
    h.run_steps(3);
    assert!(h.state().keep_awake_on);
    let saved = h
        .state()
        .store
        .as_ref()
        .unwrap()
        .setting("keep_awake")
        .unwrap();
    assert_eq!(saved.as_deref(), Some("1"), "se recuerda");
    let store = Store::in_memory().unwrap();
    store.set_setting("keep_awake", "1").unwrap();
    let h = app_with(store, Some(project("awake-on")));
    assert!(h.state().keep_awake_on);
}

/// Plan #348: con el ajuste activo, un agente trabajando mantiene el equipo despierto y la
/// barra de estado lo dice; esperar permiso no cuenta como trabajar, y apagar el ajuste lo
/// suelta (y quita el indicador). Sin el ajuste no se toma nunca.
#[test]
fn keep_awake_holds_while_an_agent_works_and_the_status_bar_says_so() {
    let _serial = serial();
    let dir = project("awake-working");
    std::fs::write(
        dir.join(".forge/agents.toml"),
        "[[agents]]\nid = \"fake\"\nname = \"Claude Code\"\ncommand = \"sleep 60\"\n",
    )
    .unwrap();
    let mut h = app(dir.clone());
    let ctx = h.ctx.clone();
    let area = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 700.0));
    h.state_mut()
        .apply(&ctx, UiCmd::AgentClick("fake".into(), false), area);
    h.run_steps(2);
    let panel = ws(h.state()).agent_panels("fake")[0];
    let session = forge_core::store::session_id_for_panel(std::process::id(), panel);
    let ev = forge_core::activity::Event {
        kind: "tool".into(),
        tool: Some("Bash".into()),
        target: Some("cargo test".into()),
        origin: Some("Claude Code".into()),
        ..Default::default()
    };
    h.state()
        .store
        .as_ref()
        .unwrap()
        .record_activity(
            &dir,
            &session,
            &ev,
            Some(&dir),
            forge_core::store::now() - 5,
        )
        .unwrap();
    h.state_mut().agent_rows.refresh();
    h.run_steps(3);
    assert!(h.state_mut().agents_working(), "el agente trabaja");
    assert!(!h.state().keep_awake.held(), "sin el ajuste no se toma");
    assert!(
        h.query_by_label_contains("despierto").is_none(),
        "ni se indica"
    );
    h.state_mut().keep_awake_on = true;
    h.run_steps(3);
    assert!(h.state().keep_awake.held(), "con el ajuste, se toma");
    h.get_by_label_contains("despierto");
    // Pide permiso: ya no trabaja (se suelta tras la pausa, que prueba forge-core).
    h.state_mut().workspaces[0].panel_event(panel, "waiting");
    h.state_mut().agent_rows.refresh();
    h.run_steps(2);
    assert!(
        !h.state_mut().agents_working(),
        "esperar permiso no es trabajar"
    );
    h.state_mut().keep_awake_on = false;
    h.run_steps(3);
    assert!(!h.state().keep_awake.held(), "apagar el ajuste lo suelta");
    assert!(h.query_by_label_contains("despierto").is_none());
}
