//! Fenêtre principale.

use crate::estimate::{History, Run};
use crate::job::{Outcome, Token};
use crate::map::{Layer, Map, Marker};
use crate::photo::Stats;
use crate::progress::{self, PHOTOS, Report};
use crate::{Result, build, ign, job, minecraft, net, palette, paths, schem, trace};
use eframe::egui::{self, Color32, RichText};
use mc_exporter::preview::{self, Camera, PreviewMesh};
use mc_exporter::registry::Registry;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Surface au-delà de laquelle l'aperçu 3D risque de saturer la mémoire.
const PREVIEW_COLUMNS: usize = 1600 * 1600;

/// Limites de hauteur d'un monde sans datapack.
const VANILLA: (i32, i32) = (-64, 319);
const ORANGE: Color32 = Color32::from_rgb(240, 180, 90);
const GREEN: Color32 = Color32::from_rgb(120, 200, 120);
const RED: Color32 = Color32::from_rgb(255, 123, 114);

/// Résultat d'une génération, écrit dans `path`.
pub struct Generated {
    pub path: PathBuf,
    pub min: [i32; 3],
    pub size: [usize; 3],
    pub buildings: Vec<build::Building>,
    pub trees: usize,
    pub warnings: Vec<String>,
    pub seconds: f64,
    pub photos: Option<Stats>,
    /// Durée de chaque étape, pour les prochaines estimations.
    pub run: Run,
}

/// Durées des étapes, relevées au fil des messages d'avancement.
#[derive(Default)]
struct Clock {
    current: Option<(String, Instant)>,
    network: f64,
    photos: Option<(Instant, f64)>,
}

impl Clock {
    fn see(&mut self, step: &str) {
        if step == PHOTOS {
            let (start, spent) = self.photos.get_or_insert((Instant::now(), 0.));
            *spent = start.elapsed().as_secs_f64();
            return;
        }
        if self.current.as_ref().is_some_and(|c| c.0 == step) {
            return;
        }
        if let Some((last, start)) = self.current.replace((step.to_string(), Instant::now())) {
            if last.starts_with("Téléchargement") {
                self.network += start.elapsed().as_secs_f64();
            }
        }
    }
}

pub fn generate(
    zone: &[[f64; 2]],
    y_offset: i32,
    reg: Option<&Registry>,
    path: &Path,
    trees: bool,
    report: Report,
) -> Result<Generated> {
    let start = Instant::now();
    let clock: Mutex<Clock> = Mutex::default();
    let report = &|step: &str, detail: &str| {
        clock.lock().unwrap_or_else(PoisonError::into_inner).see(step);
        report(step, detail);
    };
    trace::take();
    report("Couleurs des blocs du jeu", "");
    let mut catalog = reg.map(palette::catalog).transpose()?;
    if let Some(c) = catalog.as_mut().filter(|_| !trees) {
        c.trees = None;
    }
    let scene = build::build(zone, y_offset, catalog.as_ref(), report)?;
    report("Écriture du .schem", "");
    let (y0, y1) = scene.y_range();
    let mut data = Vec::new();
    schem::write(&scene, reg.and_then(|r| r.assets.jar_data_version()), &mut data)?;
    // Dernière occasion d'annuler : le fichier précédent reste intact.
    job::check();
    net::save(path, &data)?;

    let mut warnings = scene.warnings;
    if reg.is_none() {
        warnings.push("Sol en herbe : sans Minecraft, pas de palette de blocs. Télécharge-le puis régénère.".into());
    }
    if y0 < VANILLA.0 || y1 > VANILLA.1 {
        warnings.push(format!("Y de {y0} à {y1} : dépasse un monde vanilla, il faut un décalage ou un datapack."));
    }
    if scene.ignored > 0 {
        warnings.push(format!("{} emprise(s) ignorée(s) : moins de 1,5 m de haut sur le LiDAR.", scene.ignored));
    }
    let clock = clock.into_inner().unwrap_or_else(PoisonError::into_inner);
    let asked = trace::take().iter().filter(|(k, _)| k.starts_with("attente")).map(|(_, s)| s.count).sum::<usize>();
    let run = Run {
        seconds: start.elapsed().as_secs_f64(),
        network: clock.network,
        photos: clock.photos.zip(scene.photos.as_ref()).map(|((_, spent), p)| (spent, p.downloaded)),
        warm: asked == 0,
        partial: scene.photos.as_ref().is_some_and(|p| p.downloaded < p.eligible),
    };
    Ok(Generated {
        path: path.to_path_buf(),
        min: [scene.x0, y0, scene.z0],
        size: [scene.width, (y1 - y0 + 1) as usize, scene.length],
        buildings: scene.buildings,
        trees: scene.trees.count,
        warnings,
        seconds: run.seconds,
        photos: scene.photos,
        run,
    })
}

/// Une ligne de la liste d'avancement ; `seconds` est connu une fois l'étape finie.
struct Step {
    title: String,
    detail: String,
    start: Instant,
    seconds: Option<f64>,
}

enum Message {
    /// Étape en cours et son détail.
    Step(String, String),
    Place([f64; 2]),
    Generated(Generated),
    Mesh(Arc<PreviewMesh>),
    Cancelled,
    Failed(String),
    Done,
}

/// Travail en cours dans son propre fil.
struct Job {
    messages: Receiver<Message>,
    token: Token,
    start: Instant,
    /// Annoncé au départ.
    range: Option<(f64, f64)>,
}

struct App {
    map: Map,
    search: String,
    y_offset: i32,
    trees: bool,
    view_3d: bool,
    camera: Camera,
    mesh: Option<Arc<PreviewMesh>>,
    generation: u64,
    result: Option<Generated>,
    registry: Arc<Mutex<Option<Arc<Registry>>>>,
    has_jar: bool,
    job: Option<Job>,
    history: History,
    /// Enregistrement en cours : chemin écrit, ou erreur ; rien si la fenêtre a été fermée.
    saving: Option<Receiver<Option<std::result::Result<PathBuf, String>>>>,
    cancelled: bool,
    steps: Vec<Step>,
    /// Octets reçus au début du travail, puis relevés des dernières secondes.
    base: u64,
    flow: VecDeque<(Instant, u64)>,
    error: Option<String>,
    saved: Option<String>,
}

/// Ouvre la fenêtre. Si une zone est donnée, elle est générée tout de suite.
pub fn run(zone: Vec<[f64; 2]>) -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("TerraGen")
            .with_inner_size([1280., 820.])
            .with_min_inner_size([860., 540.]),
        // Tampon de profondeur de l'aperçu 3D.
        depth_buffer: 32,
        ..Default::default()
    };
    eframe::run_native(
        "terragen",
        options,
        Box::new(move |cc| {
            preview::init(cc.wgpu_render_state.as_ref().ok_or("carte graphique non prise en charge")?);
            cc.egui_ctx.set_theme(egui::Theme::Dark);
            let mut app = App {
                map: Map::new(&cc.egui_ctx),
                search: String::new(),
                y_offset: 0,
                trees: true,
                view_3d: false,
                camera: Camera::new(16.),
                mesh: None,
                generation: 0,
                result: None,
                registry: Arc::default(),
                has_jar: minecraft::find_jar().is_some(),
                job: None,
                history: History::load(),
                saving: None,
                cancelled: false,
                steps: Vec::new(),
                base: 0,
                flow: VecDeque::new(),
                error: None,
                saved: None,
            };
            if zone.len() >= 3 {
                app.map.points = zone;
                app.generate(&cc.egui_ctx);
            }
            Ok(Box::new(app))
        }),
    )
}

impl App {
    /// Lance un travail en arrière-plan ; ses messages sont lus par `poll`.
    fn start(
        &mut self,
        ctx: &egui::Context,
        step: &'static str,
        work: impl FnOnce(&(dyn Fn(Message) + Sync)) -> Result<()> + Send + 'static,
    ) {
        let (tx, messages) = channel();
        let ctx = ctx.clone();
        let token = Token::default();
        self.job = Some(Job { messages, token: token.clone(), start: Instant::now(), range: None });
        self.steps.clear();
        self.base = net::traffic().0;
        self.flow.clear();
        self.advance(step.into(), String::new());
        self.error = None;
        self.cancelled = false;
        std::thread::spawn(move || {
            let send = |m| {
                let _ = tx.send(m);
                ctx.request_repaint();
            };
            match job::run(token, || work(&send)) {
                Outcome::Completed(()) => {}
                Outcome::Cancelled => send(Message::Cancelled),
                Outcome::Failed(e) => send(Message::Failed(e)),
            }
            send(Message::Done);
        });
    }

    fn advance(&mut self, title: String, detail: String) {
        // Les photos avancent à côté des autres étapes, et se terminent à leur propre signal.
        let aside = title == PHOTOS;
        let open = self.steps.iter_mut().rev().find(|s| s.seconds.is_none() && (s.title == PHOTOS) == aside);
        if let Some(last) = open {
            if last.title == title && !(aside && detail.is_empty()) {
                last.detail = detail;
                return;
            }
            last.seconds = Some(last.start.elapsed().as_secs_f64());
        }
        if !aside || !detail.is_empty() {
            self.steps.push(Step { title, detail, start: Instant::now(), seconds: None });
        }
    }

    fn progress(&self, ui: &mut egui::Ui) {
        if let Some(job) = &self.job {
            let spent = job.start.elapsed().as_secs_f64();
            let mut text = format!("{} écoulées", progress::duration(spent));
            if let Some((lo, hi)) = job.range {
                text += &match (lo - spent, hi - spent) {
                    (_, hi) if hi <= 0. => ", plus long que prévu".to_string(),
                    (lo, hi) if lo <= 0. => format!(", encore {} au plus", progress::duration(hi)),
                    (lo, hi) => format!(", encore {} à {}", progress::duration(lo), progress::duration(hi)),
                };
            }
            ui.weak(text);
        }
        for s in &self.steps {
            ui.horizontal(|ui| match s.seconds {
                Some(t) => {
                    ui.colored_label(GREEN, "✔");
                    ui.weak(format!("{} ({t:.1} s)", s.title));
                }
                None if self.job.is_some() => {
                    ui.spinner();
                    ui.label(RichText::new(format!("{} ({:.0} s)", s.title, s.start.elapsed().as_secs_f64())).strong());
                }
                None => {
                    ui.colored_label(if self.cancelled { ORANGE } else { RED }, "✖");
                    ui.label(&s.title);
                }
            });
            if s.seconds.is_none() && !s.detail.is_empty() {
                ui.indent(&s.title, |ui| ui.label(&s.detail));
            }
        }
    }

    /// Volume reçu et débit, tant qu'un téléchargement est en cours.
    fn network(&mut self, ui: &mut egui::Ui) {
        let (received, active) = net::traffic();
        let now = Instant::now();
        self.flow.push_back((now, received));
        while self.flow.len() > 2 && now - self.flow[1].0 > Duration::from_secs(4) {
            self.flow.pop_front();
        }
        if active == 0 {
            return;
        }
        let (start, before) = self.flow[0];
        let speed = (received - before) as f64 / (now - start).as_secs_f64().max(1.) / 1e6;
        let speed = if speed < 0.005 { "en attente du serveur".into() } else { format!("{speed:.2} Mo/s") };
        ui.weak(format!("Réseau : {:.1} Mo reçus, {speed}", (received - self.base) as f64 / 1e6));
    }

    fn poll(&mut self) {
        if let Some(done) = self.saving.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.saving = None;
            match done {
                Some(Ok(path)) => self.saved = Some(format!("Enregistré : {}", path.display())),
                Some(Err(e)) => self.error = Some(format!("Enregistrement impossible : {e}")),
                None => {}
            }
        }
        let Some(job) = self.job.take() else { return };
        let mut running = true;
        loop {
            use std::sync::mpsc::TryRecvError;
            match job.messages.try_recv() {
                Ok(Message::Step(title, detail)) => self.advance(title, detail),
                Ok(Message::Place(at)) => {
                    self.map.go_to(at);
                    self.view_3d = false;
                }
                Ok(Message::Generated(g)) => {
                    self.history.learn(&self.map.points, &g.run);
                    // Une estimation moins fine la prochaine fois, rien de plus.
                    let _ = self.history.save();
                    self.map.markers = g.buildings.iter().map(marker).collect();
                    self.result = Some(g);
                }
                Ok(Message::Mesh(m)) => {
                    self.camera = Camera::new(m.radius);
                    self.mesh = Some(m);
                    self.generation += 1;
                    self.has_jar = true;
                    self.view_3d = true;
                }
                Ok(Message::Cancelled) => self.cancelled = true,
                Ok(Message::Failed(e)) => self.error = Some(e),
                Ok(Message::Done) => {
                    running = false;
                    // Après une erreur, l'étape fautive reste ouverte pour qu'on la voie.
                    if self.error.is_none() && !self.cancelled {
                        for s in self.steps.iter_mut().filter(|s| s.seconds.is_none()) {
                            s.seconds = Some(s.start.elapsed().as_secs_f64());
                        }
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if running {
                        self.error = Some("erreur interne pendant le calcul".into());
                    }
                    running = false;
                    break;
                }
            }
        }
        if running {
            self.job = Some(job);
        }
    }

    fn generate(&mut self, ctx: &egui::Context) {
        let (zone, y_offset, registry) = (self.map.points.clone(), self.y_offset, self.registry.clone());
        let trees = self.trees;
        let range = self.history.estimate(&zone).map(|e| e.range);
        self.result = None;
        self.mesh = None;
        self.saved = None;
        self.map.markers.clear();
        self.start(ctx, "Lecture des textures du jeu", move |send| {
            let path = paths::cache_dir().join("dernier.schem");
            let reg = minecraft::find_jar().map(|jar| registry_of(send, &registry, &jar)).transpose()?;
            let report = |step: &str, detail: &str| send(Message::Step(step.into(), detail.into()));
            let mut generated = generate(&zone, y_offset, reg.as_deref(), &path, trees, &report)?;
            let preview = generated.size[0] * generated.size[2] <= PREVIEW_COLUMNS;
            if !preview {
                generated.warnings.push("Zone très grande : pas d'aperçu 3D, le .schem est complet.".into());
            }
            send(Message::Generated(generated));
            match reg.filter(|_| preview) {
                Some(reg) => show_mesh(send, &reg, &path),
                None => Ok(()),
            }
        });
        if let Some(job) = &mut self.job {
            job.range = range;
        }
    }

    /// La fenêtre de choix et la copie se font à part : l'interface ne se fige pas.
    fn save(&mut self, ctx: &egui::Context) {
        let Some(result) = &self.result else { return };
        let name = format!("bte_{}_{}.schem", result.min[0], result.min[2]);
        let (from, ctx, (tx, rx)) = (result.path.clone(), ctx.clone(), channel());
        self.saving = Some(rx);
        self.saved = None;
        std::thread::spawn(move || {
            let dialog = rfd::FileDialog::new().set_file_name(name).add_filter("Schematic", &["schem"]);
            let copy = |to: PathBuf| {
                std::fs::read(&from).map_err(Into::into).and_then(|data| net::save(&to, &data)).map(|()| to)
            };
            let _ = tx.send(dialog.save_file().map(|to| copy(to).map_err(|e| e.to_string())));
            ctx.request_repaint();
        });
    }

    fn panel(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let busy = self.job.is_some();
        ui.add_space(8.);
        ui.label("Adresse ou lat, lon");
        ui.horizontal(|ui| {
            let field = ui.add(egui::TextEdit::singleline(&mut self.search).desired_width(200.));
            let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let click = ui.add_enabled(!busy, egui::Button::new("Aller")).clicked();
            if (enter || click) && !busy && !self.search.trim().is_empty() {
                let query = self.search.trim().to_string();
                self.start(&ctx, "Recherche de l'adresse", move |send| {
                    send(Message::Place(ign::locate(&query)?));
                    Ok(())
                });
            }
        });
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.map.layer, Layer::Photo, "Photo aérienne");
            ui.selectable_value(&mut self.map.layer, Layer::Plan, "Plan IGN");
        });
        ui.separator();

        ui.label(RichText::new("Zone").strong());
        ui.label("Clic : ajouter un coin. Glisser un coin : le déplacer. Clic droit : le supprimer.");
        ui.horizontal(|ui| {
            if ui.button("Annuler le dernier").clicked() {
                self.map.points.pop();
            }
            if ui.button("Effacer").clicked() {
                self.map.points.clear();
            }
        });
        ui.horizontal(|ui| {
            ui.label("Décalage Y de ta map");
            ui.add(egui::DragValue::new(&mut self.y_offset).range(-9000..=9000));
        });
        ui.checkbox(&mut self.trees, "Planter les arbres");
        ui.add_space(6.);
        if let Some(e) = self.history.estimate(&self.map.points).filter(|_| !busy) {
            ui.weak(e.to_string());
        }
        let ready = !busy && self.map.points.len() >= 3;
        if ui.add_enabled(ready, egui::Button::new(RichText::new("Générer").size(17.))).clicked() {
            self.generate(&ctx);
        }
        if let Some(job) = &self.job {
            let stopping = job.token.cancelled();
            let text = if stopping { "Annulation…" } else { "Annuler" };
            if ui.add_enabled(!stopping, egui::Button::new(text)).clicked() {
                job.token.cancel();
            }
            self.progress(ui);
            self.network(ui);
            // Les chronomètres avancent même quand le calcul n'a rien de neuf à dire.
            ctx.request_repaint_after(Duration::from_millis(200));
        } else if self.error.is_some() || self.cancelled {
            self.progress(ui);
        } else if self.steps.len() > 1 {
            ui.collapsing("Détail du calcul", |ui| self.progress(ui));
        }
        if let Some(e) = &self.error {
            ui.colored_label(RED, e);
        }
        if self.cancelled {
            ui.colored_label(ORANGE, "Annulé. Ce qui est déjà téléchargé resservira.");
        }

        let Some(r) = &self.result else { return };
        ui.separator();
        ui.label(RichText::new(format!("{} bâtiments, {} arbres", r.buildings.len(), r.trees)).strong());
        ui.label(format!("{} × {} × {} blocs, en {:.1} s", r.size[0], r.size[1], r.size[2], r.seconds));
        ui.label(format!("Coin minimum : {} {} {}", r.min[0], r.min[1], r.min[2]));
        let last: [i64; 3] = std::array::from_fn(|k| r.min[k] as i64 + r.size[k] as i64 - 1);
        ui.label(format!("Coin maximum : {} {} {}", last[0], last[1], last[2]));
        if let Some(p) = &r.photos {
            ui.label(format!("Photos de rue : {} recalées sur {}, {} utiles", p.accepted, p.eligible, p.used))
                .on_hover_text(p.to_string());
        }
        for w in &r.warnings {
            ui.colored_label(ORANGE, w);
        }
        let doubts = r.buildings.iter().filter(|b| b.doubtful()).count();
        if doubts > 0 {
            ui.colored_label(ORANGE, format!("{doubts} hauteur(s) à vérifier, cerclées en orange sur la carte."));
        }
        ui.add_space(6.);
        let path = r.path.clone();
        if ui.add_enabled(!busy && self.saving.is_none(), egui::Button::new("Enregistrer le .schem…")).clicked() {
            self.save(&ctx);
        }
        if let Some(s) = &self.saved {
            ui.label(s);
        }
        ui.add_space(6.);
        ui.label("Dans WorldEdit, après //schem load :");
        let command = "//paste -o -a";
        let hint = "Cliquer pour copier. -o : aux coordonnées BTE ; -a : sans l'air, pour ne rien effacer autour de la zone.";
        if ui.button(RichText::new(command).monospace()).on_hover_text(hint).clicked() {
            ctx.copy_text(command.into());
        }

        if !self.has_jar {
            ui.separator();
            ui.label("Minecraft n'est pas installé ici : l'aperçu 3D a besoin de ses textures.");
            if ui.add_enabled(!busy, egui::Button::new("Télécharger depuis Mojang (environ 45 Mo)")).clicked() {
                let registry = self.registry.clone();
                self.start(&ctx, "Téléchargement de Minecraft", move |send| {
                    let jar = minecraft::download_jar()?;
                    show_mesh(send, &*registry_of(send, &registry, &jar)?, &path)
                });
            }
        }
    }
}

fn registry_of(
    send: &(dyn Fn(Message) + Sync),
    slot: &Mutex<Option<Arc<Registry>>>,
    jar: &Path,
) -> Result<Arc<Registry>> {
    let mut slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(known) = &*slot {
        return Ok(known.clone());
    }
    send(Message::Step("Lecture des textures du jeu".into(), String::new()));
    Ok(slot.insert(minecraft::load_registry(jar)?).clone())
}

fn show_mesh(send: &(dyn Fn(Message) + Sync), reg: &Registry, path: &Path) -> Result<()> {
    let report = |step: &str, detail: &str| send(Message::Step(step.into(), detail.into()));
    send(Message::Mesh(minecraft::mesh(reg, path, &report)?));
    Ok(())
}

fn marker(b: &build::Building) -> Marker {
    let mut text = format!("{:.1} m du sol à la gouttière", b.gutter - b.ground);
    if let Some(r) = b.reference {
        text += &format!("\nGouttière : LiDAR {:.1} m, BD TOPO {r:.1} m", b.gutter);
    }
    Marker { at: b.center, color: schem::RGB[b.color as usize], doubt: b.doubtful(), text }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll();
        egui::Panel::right("reglages").default_size(300.).show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| self.panel(ui));
        });
        egui::Panel::top("vues").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.view_3d, false, "Carte");
                ui.add_enabled_ui(self.mesh.is_some(), |ui| {
                    ui.selectable_value(&mut self.view_3d, true, "Aperçu 3D");
                });
                if self.view_3d {
                    ui.separator();
                    ui.weak("Glisser : tourner. Clic droit : déplacer. Molette : zoomer. Double-clic : recentrer.");
                }
            });
        });
        egui::CentralPanel::no_frame().show(ui, |ui| {
            if self.view_3d && self.mesh.is_some() {
                let rect = ui.available_rect_before_wrap();
                ui.painter().rect_filled(rect, 0., Color32::from_rgb(128, 170, 220));
                preview::show(ui, rect, &mut self.camera, &self.mesh, self.generation, None);
            } else {
                self.map.show(ui);
            }
        });
    }
}
