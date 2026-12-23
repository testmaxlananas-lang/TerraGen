//! Bâtiments : murs et fenêtres d'après les photos de rue, toit d'après le LiDAR. Côté rue, un mur sans photo
//! imite son voisin le plus proche ; côté cour, il reste nu. L'intérieur reste vide,
//! seulement assombri derrière les fenêtres.

use crate::build::{Column, Rings};
use crate::ground::hash;
use crate::palette::{self, Block, Catalog, Lab};
use crate::photo::{Album, Reading, Wall};
use crate::projection::to_geo;
use crate::trees::Decor;
use crate::{job, par};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};

const DARK: &str = "minecraft:black_concrete";
const NONE: u32 = u32::MAX;
/// Ardoise : la photo aérienne voit trop mal un pan raide pour en lire la teinte.
const SLATE: [u8; 3] = [78, 79, 84];
/// Nord, est, sud, ouest.
const NAMES: [&str; 4] = ["north", "east", "south", "west"];
const STEPS: [[i32; 2]; 4] = [[0, -1], [1, 0], [0, 1], [-1, 0]];

pub struct Plot<'a> {
    /// Contour, en blocs.
    pub rings: &'a Rings,
    pub gutter: f64,
    /// Fiche de la BD TOPO : étages, matériaux, date.
    pub props: Option<&'a Value>,
    /// Monument public, d'après les lieux nommés de l'IGN.
    pub landmark: bool,
}

pub struct Town<'a> {
    pub x0: i32,
    pub z0: i32,
    pub width: usize,
    pub y_offset: i32,
    pub columns: &'a [Option<Column>],
    /// Dessus de tout, LiDAR.
    pub surface: &'a [Option<f64>],
    /// Bâtiment de chaque colonne.
    pub own: &'a [u32],
    /// Voie publique, où donnent les portes et les belles façades.
    pub street: &'a [bool],
    pub photo: &'a (dyn Fn(usize) -> Option<Lab> + Sync),
    pub catalog: &'a Catalog,
    pub album: Option<&'a Album>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Make {
    /// Un bloc de large : barre blanche devant une vitre.
    Single,
    /// Un bloc d'ouverture à cheval sur deux, entre deux murets.
    Double,
    /// Large vitrage.
    Glass,
}

/// Fenêtre à poser : première colonne, rangs du bas et du haut.
struct Window<'a> {
    u: i32,
    from: i32,
    to: i32,
    make: Make,
    shutters: Option<&'a str>,
}

/// Allure générale d'une façade photographiée, pour habiller ses voisines sans photo.
struct Look {
    id: u32,
    at: [i32; 2],
    pitch: i32,
    height: i32,
    wide: f64,
    shutters: Option<Lab>,
}

/// Volumes d'un bâtiment, avant tout choix de couleur.
struct Shell {
    edge: HashSet<usize>,
    raw: HashMap<usize, i32>,
    eave: HashMap<usize, i32>,
    /// Niveau du sol, et gouttière habituelle en demi-blocs.
    base: i32,
    usual: i32,
    unique: bool,
    fronts: Vec<Front>,
    readings: Vec<Option<Reading>>,
}

/// Côté de façade : une colonne par pas le long de l'axe dominant.
struct Front {
    /// Sens de la rue, indice dans `STEPS`.
    out: usize,
    /// Sens du parcours.
    side: usize,
    cells: Vec<[i32; 2]>,
    /// Dessus du voisin plus bas auquel chaque colonne est adossée, `i32::MIN` si elle descend jusqu'au sol.
    over: Vec<i32>,
    /// Bouts du tracé exact, en blocs.
    ends: [[f64; 2]; 2],
    street: bool,
}

struct Site {
    blocks: HashMap<(i32, usize), u16>,
    states: Vec<String>,
    index: HashMap<String, u16>,
}

impl Site {
    fn put(&mut self, y: i32, i: usize, state: &str) {
        let id = *self.index.entry(state.to_string()).or_insert_with(|| {
            self.states.push(state.to_string());
            self.states.len() as u16 - 1
        });
        self.blocks.insert((y, i), id);
    }
}

fn median(v: &mut [i32]) -> Option<i32> {
    v.sort_unstable();
    v.get(v.len() / 2).copied()
}

fn closest(blocks: &[Block], color: Lab) -> Option<&Block> {
    let gap = |b: &Block| {
        let hue = (b.color[1] - color[1]).hypot(b.color[2] - color[2]);
        // À teinte proche, le plus lisse.
        (b.color[0] - color[0]).powi(2) + (5. * hue).powi(2) + (0.6 * b.grain).powi(2)
    };
    blocks.iter().min_by(|a, b| gap(a).total_cmp(&gap(b)))
}

/// Dégradé d'une teinte ; à défaut, le bloc le plus proche.
fn tones(blocks: &[Block], color: Lab, step: f64, count: usize) -> Vec<&Block> {
    let v = palette::shades(blocks, color, step, count);
    if v.is_empty() { closest(blocks, color).into_iter().collect() } else { v }
}

fn trapdoor(kind: &str, facing: usize, half: &str, open: bool) -> String {
    let facing = NAMES[facing];
    format!("minecraft:{kind}_trapdoor[facing={facing},half={half},open={open},powered=false,waterlogged=false]")
}

/// État dont les quatre côtés sont donnés, dans l'ordre alphabétique attendu par le jeu.
fn joined(id: &str, on: [bool; 4], yes: &str, no: &str, up: &str) -> String {
    let v = on.map(|o| if o { yes } else { no });
    format!("{id}[east={},north={},south={},{up}waterlogged=false,west={}]", v[1], v[0], v[2], v[3])
}

impl Town<'_> {
    fn index(&self, [x, z]: [i32; 2]) -> Option<usize> {
        let (x, z) = (x - self.x0, z - self.z0);
        let length = self.own.len() / self.width;
        (x >= 0 && z >= 0 && (x as usize) < self.width && (z as usize) < length)
            .then(|| z as usize * self.width + x as usize)
    }

    fn place(&self, i: usize) -> [i32; 2] {
        [(i % self.width) as i32 + self.x0, (i / self.width) as i32 + self.z0]
    }

    fn near(&self, i: usize, r: i32) -> impl Iterator<Item = usize> + '_ {
        crate::build::around(self.place(i), r).filter_map(|c| self.index(c))
    }

    fn sides(&self, i: usize) -> [Option<usize>; 4] {
        STEPS.map(|s| self.index(step(self.place(i), s, 1)))
    }

    fn free(&self, c: [i32; 2]) -> Option<usize> {
        self.index(c).filter(|&i| self.own[i] == NONE)
    }

    /// Bâtit tout ; renvoie les blocs et le plus haut bloc de chaque colonne bâtie.
    pub fn raise(&self, plots: &[Plot], progress: &(dyn Fn(usize) + Sync)) -> (Decor, Vec<Option<i32>>) {
        let mut site = Site { blocks: HashMap::new(), states: Vec::new(), index: HashMap::new() };
        let mut tops = vec![None; self.own.len()];
        // Enduit, pierre de taille, zinc : des blocs lisses, sans dessin qui se répète.
        let calm = |b: &&Block| b.uniform && b.grain < 6.5 && b.motif < 4.5;
        let smooth: Vec<Block> = self.catalog.blocks.iter().filter(calm).cloned().collect();
        let mut members = vec![Vec::new(); plots.len()];
        for (i, &id) in self.own.iter().enumerate().filter(|(i, id)| **id != NONE && self.columns[*i].is_some()) {
            members[id as usize].push(i);
        }
        // Les bâtiments se lisent indépendamment les uns des autres : un par fil. De proche en proche, pour que des
        // voisins, vus sur les mêmes photos, les trouvent encore ouvertes.
        let tile = |id: usize| members[id].first().map(|&i| (i / self.width / 32, i % self.width / 32));
        let mut order: Vec<usize> = (0..plots.len()).collect();
        order.sort_by_key(|&id| (tile(id), id));
        let done = AtomicUsize::new(0);
        let mut shells: Vec<(usize, Option<Shell>)> = par::each(plots.len(), &|k| {
            let id = order[k];
            let shell = self.shell(id as u32, &plots[id], &members[id]);
            progress(done.fetch_add(1, Ordering::Relaxed));
            (id, shell)
        });
        shells.sort_unstable_by_key(|s| s.0);
        let shells: Vec<Option<Shell>> = shells.into_iter().map(|s| s.1).collect();
        let looks: Vec<Look> = shells
            .iter()
            .enumerate()
            .filter_map(|(id, s)| s.as_ref().map(|s| self.looks(id as u32, s)))
            .flatten()
            .collect();
        let faces: Vec<Block> = smooth.iter().chain(self.catalog.sides.iter().filter(calm)).cloned().collect();
        let colors = self.colors(plots, &shells, &members);
        for (id, shell) in shells.iter().enumerate() {
            job::check();
            if let Some(shell) = shell {
                let color = colors[id];
                self.house(
                    id as u32,
                    &plots[id],
                    shell,
                    &members[id],
                    &looks,
                    color,
                    [&smooth, &faces],
                    &mut site,
                    &mut tops,
                );
            }
        }
        let mut blocks: Vec<(i32, usize, u16)> = site.blocks.into_iter().map(|((y, i), s)| (y, i, s)).collect();
        blocks.sort_unstable();
        (Decor { states: site.states, blocks, count: plots.len() }, tops)
    }

    fn shell(&self, id: u32, plot: &Plot, cells: &[usize]) -> Option<Shell> {
        let mine = |i: usize| self.own[i] == id;
        if cells.len() < 6 {
            return None;
        }
        let edge: HashSet<usize> =
            cells.iter().copied().filter(|&i| self.sides(i).iter().any(|j| j.is_none_or(|j| !mine(j)))).collect();
        let ground = |i: usize| self.columns[i].map_or(0, |c| c.water.unwrap_or(c.ground));
        let base = median(&mut cells.iter().map(|&i| ground(i)).collect::<Vec<_>>()).unwrap();

        // Toit en demi-blocs. Au bord, le LiDAR mélange toit et rue : on lit juste derrière.
        let gutter = plot.gutter + self.y_offset as f64;
        let height = |i: usize| -> i32 {
            for r in 1..=3 {
                let mut v: Vec<i32> = self
                    .near(i, r)
                    .filter(|&j| mine(j) && !edge.contains(&j))
                    .filter_map(|j| Some((2. * (self.surface[j]? + self.y_offset as f64 + 0.5)).round() as i32))
                    .collect();
                if v.len() >= 3 {
                    return median(&mut v).unwrap();
                }
            }
            (2. * (gutter + 0.5)).round() as i32
        };
        // Église, monument, château : aucun module d'immeuble, et ni dôme ni clocher rabotés.
        let text = |k: &str| plot.props.and_then(|p| p[k].as_str()).unwrap_or("");
        let unique = plot.landmark || is_unique(text("nature"), text("usage_1"));
        // Un sol plus haut que la gouttière annoncée ne doit pas inverser les bornes.
        let limit = if unique { i32::MAX } else { ((2. * gutter) as i32 + 24).max(2 * base + 6) };
        let raw: HashMap<usize, i32> = cells.iter().map(|&i| (i, height(i).clamp(2 * base + 6, limit))).collect();
        // Haut des murs : médiane le long du bord, pour des façades bien droites.
        let straight = |r: i32, of: &HashMap<usize, i32>| -> HashMap<usize, i32> {
            let level = |i: usize| {
                median(&mut self.near(i, r).filter(|j| edge.contains(j)).map(|j| of[&j]).collect::<Vec<_>>()).unwrap()
            };
            edge.iter().map(|&i| (i, level(i))).collect()
        };
        let mut eaves = straight(3, &straight(5, &raw));
        let usual = median(&mut eaves.values().copied().collect::<Vec<_>>()).unwrap();
        eaves.values_mut().filter(|v| (**v - usual).abs() <= 3).for_each(|v| *v = usual);
        let whole = |of: &HashMap<usize, i32>| -> HashMap<usize, i32> {
            of.iter().map(|(&i, &t)| (i, t.div_euclid(2) - 1)).collect()
        };
        let rough = whole(&eaves);
        let fronts: Vec<Front> = plot.rings.iter().flat_map(|r| self.fronts(r, &mine, &rough)).collect();
        if !unique {
            // Une façade droite a une seule corniche : un creux court est une erreur du LiDAR, pas une marche.
            let mut order: Vec<&Front> = fronts.iter().collect();
            order.sort_by_key(|f| f.cells.len());
            let mut fixed: HashMap<usize, i32> = HashMap::new();
            for front in order {
                let on: Vec<usize> = front.cells.iter().map(|c| self.index(*c).unwrap()).collect();
                // La hauteur est lue un bloc derrière le mur : sur un brisis, le toit y est déjà monté d'un cran.
                let back = STEPS[(front.out + 2) % 4];
                let at = |c: &[i32; 2], d: i32| {
                    self.index(step(*c, back, d)).filter(|&i| mine(i)).and_then(|i| self.surface[i])
                };
                let climb = |c: &[i32; 2]| Some(((at(c, 2)? - at(c, 1)?) * 10.).round() as i32);
                let climb = median(&mut front.cells.iter().filter_map(climb).collect::<Vec<_>>()).unwrap_or(0);
                let lower = if climb >= 8 { 2 * (climb as f64 / 10.).round().min(3.) as i32 } else { 0 };
                let flat = level(&on.iter().map(|i| eaves[i]).collect::<Vec<_>>(), 24).into_iter().map(|t| t - lower);
                fixed.extend(on.into_iter().zip(flat));
            }
            // Coins et recoins : la hauteur de la façade la plus proche, si elle est voisine de la leur.
            for (&i, v) in &mut eaves {
                let near = fixed.get(&i).copied().or_else(|| {
                    let close =
                        |r| self.near(i, r).filter_map(|j| fixed.get(&j).copied()).min_by_key(|t| (t - *v).abs());
                    close(1).or_else(|| close(2)).filter(|t| (t - *v).abs() <= 6)
                });
                *v = near.unwrap_or(*v);
            }
        }
        let usual = if unique { usual } else { median(&mut eaves.values().copied().collect::<Vec<_>>()).unwrap() };
        let eave = whole(&eaves);
        if std::env::var_os("TERRAGEN_FACADES").is_some() && !unique {
            for f in fronts.iter().filter(|f| f.street) {
                let count = |of: &HashMap<usize, i32>| {
                    let line: Vec<i32> = f.cells.iter().map(|c| of[&self.index(*c).unwrap()]).collect();
                    line.windows(2).filter(|w| w[0] != w[1]).count()
                };
                println!("CORNICHE {} {} {}", f.cells.len(), count(&rough), count(&eave));
            }
        }
        let readings = fronts.iter().map(|f| self.read(f, &eave)).collect();
        Some(Shell { edge, raw, eave, base, usual, unique, fronts, readings })
    }

    /// Lecture d'une façade sur la meilleure photo qui la voit.
    fn read(&self, front: &Front, eave: &HashMap<usize, i32>) -> Option<Reading> {
        let album = self.album?;
        let level = |c: &[i32; 2]| self.index(step(*c, STEPS[front.out], 1)).and_then(|i| self.columns[i]);
        let low = median(&mut front.cells.iter().filter_map(level).map(|c| c.ground + 1).collect::<Vec<_>>())?;
        let high = median(&mut front.cells.iter().map(|c| eave[&self.index(*c).unwrap()] + 1).collect::<Vec<_>>())?;
        if high - low < 3 {
            return None;
        }
        let middle = front.cells[front.cells.len() / 2];
        let before = step(middle, STEPS[front.out], 1).map(|v| v as f64 + 0.5);
        let geo = |p: [f64; 2]| to_geo(p[0], p[1]);
        let wall = Wall {
            ends: [geo(front.ends[0])?, geo(front.ends[1])?],
            front: geo(before)?,
            length: front.cells.len(),
            low,
            high,
            zero: -0.5 - self.y_offset as f64,
        };
        album.read(&wall, &|a, b, eye| self.shown(a, b, eye))
    }

    /// Hauteur, en blocs, à partir de laquelle le mur en `a` se voit depuis `b`, à l'altitude `eye`,
    /// par-dessus les bâtiments de la zone.
    fn shown(&self, a: [f64; 2], b: [f64; 2], eye: f64) -> f64 {
        let block = |p: [f64; 2]| crate::projection::from_geo(p[0], p[1]);
        let (Some(a), Some(b)) = (block(a), block(b)) else { return f64::MAX };
        let eye = eye + self.y_offset as f64;
        let over = (1..60).filter_map(|k| {
            let t = k as f64 / 62.;
            let p = [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t].map(|v| v.floor() as i32);
            let i = self.index(p).filter(|&i| self.own[i] != NONE)?;
            let top = self.surface[i].map_or(f64::MAX, |s| s + self.y_offset as f64 + 0.5);
            Some(if top == f64::MAX { top } else { (top - eye * t) / (1. - t) })
        });
        over.fold(f64::MIN, f64::max)
    }

    fn looks(&self, id: u32, shell: &Shell) -> Vec<Look> {
        let look = |(front, reading): (&Front, &Option<Reading>)| {
            let reading = reading.as_ref().filter(|r| r.sure)?;
            let mut holes: Vec<_> = reading.holes.iter().collect();
            holes.sort_by(|a, b| a.x[0].total_cmp(&b.x[0]));
            let mid = |h: &crate::photo::Hole| [(h.x[0] + h.x[1]) / 2., (h.y[0] + h.y[1]) / 2.];
            // Écart entre voisines d'un même étage.
            let next = |k: usize| {
                let from = mid(holes[k]);
                let gap = |h: &&crate::photo::Hole| mid(h)[0] - from[0];
                holes[k + 1..]
                    .iter()
                    .find(|h| (mid(h)[1] - from[1]).abs() < 0.8 && gap(h) > 1.)
                    .map(|h| gap(h).round() as i32)
            };
            let pitch = median(&mut (0..holes.len()).filter_map(next).collect::<Vec<_>>());
            let height = median(&mut holes.iter().map(|h| (h.y[1] - h.y[0]).round() as i32).collect::<Vec<_>>());
            let mut wide: Vec<f64> = holes.iter().map(|h| h.x[1] - h.x[0]).collect();
            wide.sort_by(f64::total_cmp);
            let mut shutters: Vec<Lab> = holes.iter().filter_map(|h| h.shutters).collect();
            shutters.sort_by(|a, b| a[0].total_cmp(&b[0]));
            Some(Look {
                id,
                at: front.cells[front.cells.len() / 2],
                pitch: pitch.unwrap_or(0).clamp(0, 6),
                height: height.unwrap_or(2).clamp(2, 3),
                wide: wide.get(wide.len() / 2).copied().unwrap_or(1.),
                shutters: (2 * shutters.len() > holes.len()).then(|| shutters[shutters.len() / 2]),
            })
        };
        shell.fronts.iter().zip(&shell.readings).filter_map(look).collect()
    }

    /// Couleur des murs de chaque bâtiment : ce que disent ses photos, pondéré par ce que montre son quartier.
    /// Rien n'est propre à une ville : un quartier uni ramène à lui une photo isolée qui détonne,
    /// un quartier bariolé laisse chacun sa teinte, et un mur vu sur plusieurs photos garde toujours la sienne.
    fn colors(&self, plots: &[Plot], shells: &[Option<Shell>], members: &[Vec<usize>]) -> Vec<Lab> {
        struct Seen {
            id: usize,
            at: [i32; 2],
            /// Clarté, puis teinte ramenée à la même clarté.
            value: Lab,
            trust: f64,
        }
        // Désaccord mesuré entre deux photos d'un même mur, dans six villes.
        const NOISE: Lab = [5., 0.6, 1.1];
        let middle = |mut v: Vec<f64>| {
            v.sort_by(f64::total_cmp);
            v[v.len() / 2]
        };
        let make =
            |id: usize| plots[id].props.and_then(|p| p["materiaux_des_murs"].as_str()).and_then(|m| m.chars().next());
        let away = |a: [i32; 2], b: [i32; 2]| (a[0] - b[0]).pow(2) + (a[1] - b[1]).pow(2);
        let see = |(id, shell): (usize, &Option<Shell>)| {
            let shell = shell.as_ref()?;
            let walls = shell.fronts.iter().zip(&shell.readings).filter_map(|(f, r)| Some((f, r.as_ref()?)));
            let all: Vec<_> = walls
                .filter(|(_, r)| r.trust > 0.)
                .map(|(f, r)| (r.trust * (f.cells.len() as f64).sqrt(), r.trust, r.color))
                .collect();
            let whole: f64 = all.iter().map(|a| a.0).sum();
            // Médiane pondérée : un pignon peint ne change pas la couleur de l'immeuble.
            let value = [0, 1, 2].map(|k| {
                let one = |c: Lab| if k == 0 { c[0] } else { crate::photo::tint(c)[k - 1] };
                let mut v: Vec<_> = all.iter().map(|a| (one(a.2), a.0)).collect();
                v.sort_by(|a, b| a.0.total_cmp(&b.0));
                let mut sum = 0.;
                let half = v.iter().find(|x| {
                    sum += x.1;
                    2. * sum >= whole
                });
                half.map(|x| x.0)
            });
            let [Some(l), Some(a), Some(b)] = value else { return None };
            let trust = all.iter().map(|a| a.1).sum();
            Some(Seen { id, at: self.place(members[id][0]), value: [l, a, b], trust })
        };
        let seen: Vec<Seen> = shells.iter().enumerate().filter_map(see).collect();
        let settle = |s: &Seen| -> Lab {
            let mut near: Vec<&Seen> = seen.iter().filter(|o| o.id != s.id && away(o.at, s.at) < 200 * 200).collect();
            near.sort_by_key(|o| away(o.at, s.at));
            near.truncate(24);
            if near.len() < 4 {
                return s.value;
            }
            std::array::from_fn(|k| {
                let usual = middle(near.iter().map(|o| o.value[k]).collect());
                // Écart quadratique et non médian : quelques murs saumon dans une rue beige sont de vrais murs.
                let spread = near.iter().map(|o| (o.value[k] - usual).powi(2)).sum::<f64>() / near.len() as f64;
                let blur = near.iter().map(|o| NOISE[k].powi(2) / o.trust).sum::<f64>() / near.len() as f64;
                // Variété réelle du quartier, une fois ôté ce que le bruit des photos y ajoute.
                let real = (spread - blur).max((0.5 * NOISE[k]).powi(2));
                let own = NOISE[k].powi(2) / s.trust;
                (s.value[k] * real + usual * own) / (real + own)
            })
        };
        let settled: Vec<(&Seen, Lab)> = seen.iter().map(|s| (s, settle(s))).collect();
        let color = |id: usize| -> Lab {
            let Some(shell) = &shells[id] else { return [0.; 3] };
            if let Some(own) = settled.iter().find(|s| s.0.id == id) {
                return own.1;
            }
            // Jamais photographié : le voisin de même matériau, sinon ce matériau dans toute la zone.
            let at = self.place(members[id][0]);
            let made = make(id).filter(|m| ('1'..='6').contains(m));
            let same = |o: usize| made.is_some() && make(o) == made;
            let far = |s: &&(&Seen, Lab)| away(s.0.at, at) * if same(s.0.id) { 1 } else { 4 };
            let next = settled.iter().min_by_key(far).filter(|s| far(s) < 90 * 90 && !shell.unique);
            let alike: Vec<Lab> = settled.iter().filter(|s| same(s.0.id)).map(|s| s.1).collect();
            if let Some(next) = next {
                return next.1;
            }
            if alike.len() >= 3 && !shell.unique {
                return std::array::from_fn(|k| middle(alike.iter().map(|c| c[k]).collect()));
            }
            let c = palette::from_srgb(match made {
                Some('2') => [196, 184, 164],
                Some('4') => [178, 142, 124],
                Some('1') => [206, 191, 166],
                Some('3') => [202, 199, 193],
                _ => [208, 196, 175],
            });
            let [a, b] = crate::photo::tint(c);
            [c[0], a, b]
        };
        let back = |c: Lab| [c[0], c[1] * c[0] / 75., c[2] * c[0] / 75.];
        (0..plots.len()).map(|id| back(color(id))).collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn house(
        &self,
        id: u32,
        plot: &Plot,
        shell: &Shell,
        cells: &[usize],
        looks: &[Look],
        color: Lab,
        [smooth, faces]: [&[Block]; 2],
        site: &mut Site,
        tops: &mut [Option<i32>],
    ) {
        let Shell { edge, raw, eave, base, usual, unique, fronts, readings } = shell;
        let (base, usual, unique) = (*base, *usual, *unique);
        let mine = |i: usize| self.own[i] == id;
        let ground = |i: usize| self.columns[i].map_or(0, |c| c.water.unwrap_or(c.ground));
        let top = |i: usize| eave.get(&i).map_or_else(|| raw[&i], |e| 2 * (e + 1));
        let rise = usual.div_euclid(2) - 1 - base;
        let known = plot.props.and_then(|p| p["nombre_d_etages"].as_f64()).map(|n| n as i32);
        let storeys = known
            .filter(|&n| n > 0 && (2.6..4.6).contains(&(rise as f64 / n as f64)))
            .unwrap_or((rise as f64 / 3.2).round() as i32)
            .max(1);
        let luck = |k: i64| hash(self.place(cells[0])[0] as i64, self.place(cells[0])[1] as i64, 900 + k as u64);

        let plain = Look { id: NONE, at: [0; 2], pitch: 3, height: 2, wide: 1., shutters: None };
        let nearest = |at: [i32; 2], windows: bool| {
            let far = |l: &&Look| {
                let d = (l.at[0] - at[0]).pow(2) + (l.at[1] - at[1]).pow(2);
                if l.id == id { d / 100 } else { d }
            };
            let near = looks.iter().filter(|l| !windows || l.pitch >= 2).min_by_key(far);
            // Trop loin pour copier ses volets, mais mieux qu'un mur aveugle : la travée la plus courante.
            near.filter(|l| far(l) < 90 * 90).unwrap_or(&plain)
        };
        // Le jeu assombrit les faces verticales : à bloc égal, le mur paraîtrait plus foncé que sur la photo.
        let color = {
            let lift = (color[0] * 1.12).min(92.).max(color[0]) / color[0].max(1e-6);
            color.map(|v| v * lift)
        };
        // Même teinte et même clarté sur tout le dégradé, quitte à n'avoir que deux nuances.
        // Faute de bloc à la bonne clarté, un mur trop clair passe mieux qu'un mur trop sombre.
        let near = |hue: f64, light: f64| -> Vec<Block> {
            let fits = |b: &&Block| {
                // Un bloc plus froid que le mur se voit tout de suite, un plus chaud passe.
                let cold = color[2] - b.color[2] > 0.6 * hue;
                // Pareil pour un bloc rosé sur de la pierre qui ne l'est pas.
                let pink = b.color[1] - color[1] > 0.4 * hue;
                let gap = (b.color[1] - color[1]).hypot(b.color[2] - color[2]);
                gap < hue && !cold && !pink && (-light.min(7.)..light).contains(&(b.color[0] - color[0]))
            };
            faces.iter().filter(fits).cloned().collect()
        };
        // Le milieu du mur prend la nuance la plus claire : c'est elle qui doit avoir la couleur lue.
        let main = |count: usize| [color[0] - 2. * (count - 1) as f64, color[1], color[2]];
        let kin = [(1.8, 9., 3), (2.6, 9., 3), (2.6, 9., 2), (2.6, 15., 2), (3.9, 10., 2), (3.9, 15., 2)]
            .iter()
            .map(|&(hue, light, count)| (near(hue, light), count))
            .find(|(v, count)| palette::shades(v, main(*count), 4., *count).len() == *count);
        let wall = match &kin {
            Some((kin, count)) => tones(kin, main(*count), 4., *count),
            // Aucun bloc de cette couleur : on part du plus ressemblant. Un mur vif doit rester vif, quitte à
            // foncer ; un mur pâle doit rester clair, quitte à perdre un peu de sa teinte.
            None => {
                let weight = if color[1].hypot(color[2]) > 7. { 6. } else { 3. };
                let gap = |b: &Block| {
                    let hue = (b.color[1] - color[1]).hypot(b.color[2] - color[2]);
                    (b.color[0] - color[0]).powi(2) + (weight * hue).powi(2)
                };
                // Plus froid que le mur, un bloc vire au rose ou au gris.
                let warm = |b: &&Block| color[2] - b.color[2] < 2.2;
                let Some(best) = faces.iter().filter(warm).min_by(|a, b| gap(a).total_cmp(&gap(b))) else { return };
                let alike = |b: &&Block| {
                    (b.color[1] - best.color[1]).hypot(b.color[2] - best.color[2]) < 2.6
                        && (-9. ..0.1).contains(&(b.color[0] - best.color[0]))
                };
                let kin: Vec<Block> = faces.iter().filter(alike).cloned().collect();
                let two = palette::shades(&kin, [best.color[0] - 2., best.color[1], best.color[2]], 4., 2);
                if two.len() == 2 {
                    two.iter().filter_map(|t| faces.iter().find(|b| b.state == t.state)).collect()
                } else {
                    vec![best]
                }
            }
        };
        if std::env::var_os("TERRAGEN_FACADES").is_some() {
            let names: Vec<_> = wall.iter().map(|b| &b.state[10..]).collect();
            let at = self.place(cells[0]);
            println!("bâtiment {id} {at:?} : teinte {:?} {color:.1?} {names:?}", palette::to_srgb(color));
        }
        let light = wall[wall.len() - 1];
        let (Some(pillar), Some(stairs)) =
            (closest(&self.catalog.walls, light.color), closest(&self.catalog.stairs, light.color))
        else {
            return;
        };
        // Pas de muret ni d'escalier dans cette teinte (brique) : encadrements en pierre.
        let stone = palette::from_srgb([212, 205, 192]);
        let trim = |own, blocks| {
            let hue = |b: &Block| (b.color[1] - light.color[1]).hypot(b.color[2] - light.color[2]);
            if hue(own) > 1.5 { closest(blocks, stone).unwrap_or(own) } else { own }
        };
        let (pillar, stairs) = (trim(pillar, &self.catalog.walls), trim(stairs, &self.catalog.stairs));
        // Un comble à la Mansart a deux toits : un bord raide en ardoise, un dessus presque plat en zinc.
        let tilt = |i: usize| -> f64 {
            let at = |k: usize| self.sides(i)[k].filter(|&j| mine(j)).map_or(top(i), |j| top(j));
            ((at(0) - at(2)) as f64 / 4.).hypot((at(1) - at(3)) as f64 / 4.)
        };
        let inner: Vec<usize> = cells.iter().copied().filter(|i| !edge.contains(i)).collect();
        let leaning: HashSet<usize> = inner.iter().copied().filter(|&i| tilt(i) >= 0.8).collect();
        let steep: HashSet<usize> = inner
            .iter()
            .copied()
            .filter(|&i| self.near(i, 1).filter(|j| leaning.contains(j) || edge.contains(j) && mine(*j)).count() >= 5)
            .filter(|i| leaning.contains(i))
            .collect();
        let typical = |part: &[usize]| -> Option<Lab> {
            let mut seen: Vec<Lab> = part.iter().filter_map(|&i| (self.photo)(i)).collect();
            seen.sort_by(|a, b| a[0].total_cmp(&b[0]));
            // Un pan à l'ombre paraît plus sombre qu'il n'est : on lit plutôt du côté clair.
            let middle = &seen[seen.len() * 4 / 10..(seen.len() * 85).div_ceil(100)];
            let mean = |k: usize| middle.iter().map(|c| c[k]).sum::<f64>() / middle.len() as f64;
            (!middle.is_empty()).then(|| [mean(0), mean(1), mean(2)])
        };
        let flat: Vec<usize> = inner.iter().copied().filter(|i| !steep.contains(i)).collect();
        let level = |part: &mut dyn Iterator<Item = usize>| median(&mut part.map(top).collect::<Vec<_>>());
        let above = level(&mut flat.iter().copied()) > level(&mut steep.iter().copied());
        let cover = typical(if flat.len() >= 12 { &flat } else { &inner }).unwrap_or([55., 0., 0.]);
        // Tuile et ardoise couvrent tout le toit ; seul le zinc, gris et clair, se pose sur un brisis d'ardoise.
        let zinc = cover[1].hypot(cover[2]) < 3. && cover[0] > 50.;
        let mansard = !unique && zinc && above && 10 * steep.len() >= inner.len() && flat.len() >= 12;
        let tiles = tones(smooth, cover, 4., 3);
        let slabs: Vec<&Block> = tiles.iter().filter_map(|t| closest(&self.catalog.slabs, t.color)).collect();
        let slate = tones(smooth, palette::from_srgb(SLATE), 3., 3);
        let slate_slab = closest(&self.catalog.slabs, palette::from_srgb(SLATE));
        if std::env::var_os("TERRAGEN_FACADES").is_some() {
            println!("TOIT {id} mansart {mansard} raide {} plat {} {cover:.1?}", steep.len(), flat.len());
        }

        // Murs : sombre au pied et sous la corniche, clair au milieu.
        for &i in edge {
            let foot = self.sides(i).iter().flatten().filter(|&&j| !mine(j)).map(|&j| ground(j)).min();
            let (low, high) = (foot.unwrap_or(ground(i)).max(ground(i)) + 1, eave[&i]);
            for y in ground(i) + 1..=high {
                let k = (high - y).min((y - low).max(0)) as usize;
                site.put(y, i, &wall[k.min(wall.len() - 1)].state);
            }
            // La couverture va jusqu'au bord : sinon chaque toit est cerné d'un liseré clair.
            if !unique {
                site.put(high, i, if mansard { &slate[0].state } else { &tiles[0].state });
            }
            tops[i] = Some(high);
        }
        let eave_near = |i: usize| usual.div_euclid(2).min(top(i).div_euclid(2));
        // Toit creux : juste de quoi fermer jusqu'au voisin le plus bas.
        let peak = cells.iter().map(|&i| top(i)).max().unwrap();
        for &i in cells.iter().filter(|i| !edge.contains(i)) {
            let t = top(i);
            let around = self.sides(i).into_iter().flatten().filter(|&j| raw.contains_key(&j)).map(top).min();
            let full = t.div_euclid(2) - 1;
            let bottom = (around.unwrap_or(t).div_euclid(2)).min(full).max(ground(i) + 1);
            let shade = |n: usize| ((t - usual).max(0) as usize * n / (peak - usual + 1).max(1) as usize).min(n - 1);
            // Dôme, tambour, clocher : une paroi raide est en pierre, pas en couverture.
            // De même un décroché de plus d'un étage : c'est le mur du corps le plus haut.
            let sheer = if unique { full - bottom >= 1 } else { full - bottom >= 4 };
            let dark = mansard && steep.contains(&i);
            let skin = match (sheer, dark) {
                (true, _) => light,
                (_, true) => slate[(full - eave_near(i)).clamp(0, slate.len() as i32 - 1) as usize],
                _ => tiles[shade(tiles.len())],
            };
            for y in bottom..=full {
                site.put(y, i, &skin.state);
            }
            if t % 2 != 0 && !slabs.is_empty() {
                let own = closest(&self.catalog.slabs, light.color).filter(|_| sheer);
                let own = own.or(slate_slab.filter(|_| dark));
                let slab = &own.unwrap_or(slabs[shade(slabs.len())]).state;
                site.put(full + 1, i, &format!("{slab}[type=bottom,waterlogged=false]"));
            }
            tops[i] = Some(full + t.rem_euclid(2));
        }

        // Le dernier rang, sous la corniche, reste plein.
        if unique {
            return;
        }
        for (i, high) in self.chimneys(cells, edge, &top) {
            let full = top(i).div_euclid(2) - 1;
            let red = (self.photo)(i).is_some_and(|c| c[1] > 6.);
            let skin = if red { "minecraft:bricks" } else { &light.state };
            (full + 1..=full + high).for_each(|y| site.put(y, i, skin));
            site.put(full + high + 1, i, "minecraft:flower_pot");
            tops[i] = Some(full + high + 1);
        }
        let floor = |k: i32| base + 1 + (k as f64 * (rise - 1) as f64 / storeys as f64).round() as i32;
        let around = Around { town: self, eave, edge, tops, id, smooth };
        let read = |k: usize| readings[k].as_ref().is_some_and(|r| r.legible);
        let fake = |k: usize| fronts[k].street && !read(k);
        let main = (0..fronts.len()).filter(|&k| fake(k)).max_by_key(|&k| fronts[k].cells.len());
        let any = (0..fronts.len()).any(read);
        if std::env::var_os("TERRAGEN_FACADES").is_some() {
            for (k, f) in fronts.iter().enumerate() {
                let c = f.cells[f.cells.len() / 2];
                let why = if read(k) {
                    "lue"
                } else if !f.street {
                    "cour"
                } else if nearest(c, true).id == NONE {
                    "travée-courante"
                } else {
                    "imitee"
                };
                println!("MUR {id} {why} {} {} {}", f.cells.len(), c[0], c[1]);
            }
        }
        for (k, front) in fronts.iter().enumerate() {
            if let Some(reading) = readings[k].as_ref().filter(|r| r.legible) {
                around.copy(front, reading, pillar, site);
                // Étages du bas cachés à la photo par un petit bâtiment : même rythme que le reste.
                if front.street && reading.low > base + 4 {
                    let look = nearest(front.cells[front.cells.len() / 2], true);
                    around.imitate(front, look, storeys, &floor, None, reading.low, pillar, site);
                }
            } else if front.street {
                let look = nearest(front.cells[front.cells.len() / 2], true);
                let door =
                    (main == Some(k) && !any).then(|| ["dark_oak", "spruce", "oak"][(3. * luck(4)) as usize % 3]);
                around.imitate(front, look, storeys, &floor, door, i32::MAX, pillar, site);
            }
            if front.street && storeys >= 3 {
                around.cornice(front, stairs, site);
            }
            if mansard && front.street {
                let look = nearest(front.cells[front.cells.len() / 2], true);
                let roof = closest(&self.catalog.slabs, tiles[tiles.len() - 1].color);
                around.dormers(front, look, &light.state, roof, &top, site);
            }
        }
    }

    /// Souches de cheminées : petites bosses étroites que le LiDAR voit dépasser du toit, avec leur hauteur.
    fn chimneys(&self, cells: &[usize], edge: &HashSet<usize>, top: &dyn Fn(usize) -> i32) -> Vec<(usize, i32)> {
        let rise = |i: usize| -> Option<i32> {
            // Au bord de la rue, le LiDAR mélange toit et vide ; entre deux immeubles, il est juste.
            if edge.contains(&i) && self.sides(i).iter().any(|j| j.is_none_or(|j| self.own[j] == NONE)) {
                return None;
            }
            let over = self.surface[i]? + self.y_offset as f64 + 0.5 - top(i) as f64 / 2.;
            (over >= 1.).then(|| over.round() as i32)
        };
        let mut left: HashMap<usize, i32> = cells.iter().filter_map(|&i| Some((i, rise(i)?))).collect();
        let mut out = Vec::new();
        for &start in cells {
            let Some(high) = left.remove(&start) else { continue };
            let mut group = vec![(start, high)];
            let mut k = 0;
            while k < group.len() {
                for j in self.near(group[k].0, 1) {
                    group.extend(left.remove(&j).map(|h| (j, h)));
                }
                k += 1;
            }
            // Plus large ou plus haut : lucarne, cage d'ascenseur ou arbre.
            let across = |axis: usize| {
                let v = group.iter().map(|g| self.place(g.0)[axis]);
                v.clone().max().unwrap() - v.min().unwrap() + 1
            };
            let high = median(&mut group.iter().map(|g| g.1).collect::<Vec<_>>()).unwrap();
            if across(0).min(across(1)) <= 2 && group.len() <= 10 && high <= 4 {
                out.extend(group.iter().map(|g| (g.0, high)));
            }
        }
        out
    }

    /// Façades libres d'un contour : côtés presque droits, sans les parties collées à un voisin.
    fn fronts(&self, ring: &[[f64; 2]], mine: &dyn Fn(usize) -> bool, eave: &HashMap<usize, i32>) -> Vec<Front> {
        let mut points: Vec<[f64; 2]> = ring.to_vec();
        points.dedup_by(|a, b| (a[0] - b[0]).hypot(a[1] - b[1]) < 0.3);
        if points.first() == points.last() {
            points.pop();
        }
        let corners = simplify(&points, 1.);
        let mut out = Vec::new();
        for k in 0..corners.len() {
            let (a, b) = (corners[k], corners[(k + 1) % corners.len()]);
            let (dx, dz) = (b[0] - a[0], b[1] - a[1]);
            if dx.hypot(dz) < 3. {
                continue;
            }
            let along = if dx.abs() >= dz.abs() { 0 } else { 1 };
            let (a, b) = if a[along] <= b[along] { (a, b) } else { (b, a) };
            let slope = (b[1 - along] - a[1 - along]) / (b[along] - a[along]);
            let side = if along == 0 { 1 } else { 2 };
            // Bloc de bord le plus proche du tracé, vers l'un ou l'autre côté.
            // Libre devant, ou adossé à un voisin nettement plus bas : au-dessus de lui, c'est encore une façade.
            let clear = |c: [i32; 2], facing: usize| -> Option<i32> {
                let mut over = i32::MIN;
                for d in 1..=2 {
                    let j = self.index(step(c, STEPS[facing], d))?;
                    if self.own[j] != NONE {
                        if mine(j) {
                            return None;
                        }
                        over = over.max((self.surface[j]? + self.y_offset as f64 + 0.5).ceil() as i32);
                    }
                }
                let high = eave.get(&self.index(c)?)?;
                (over == i32::MIN || over + 4 <= *high).then_some(over)
            };
            let find = |u: i32, facing: usize| -> Option<([i32; 2], i32)> {
                let v = (a[1 - along] + (u as f64 + 0.5 - a[along]) * slope).floor() as i32;
                [0, 1, -1, 2, -2, 3, -3].into_iter().find_map(|o| {
                    let c = if along == 0 { [u, v + o] } else { [v + o, u] };
                    let inside = self.index(c).is_some_and(mine);
                    clear(c, facing).filter(|_| inside).map(|over| (c, over))
                })
            };
            for facing in if along == 0 { [0, 2] } else { [1, 3] } {
                let mut run: Vec<([i32; 2], i32)> = Vec::new();
                for u in a[along].floor() as i32..=b[along].floor() as i32 + 1 {
                    let cell = find(u, facing).filter(|_| u <= b[along].floor() as i32);
                    if let Some(c) = cell {
                        run.push(c);
                    } else if run.len() >= 3 {
                        let (cells, over): (Vec<_>, Vec<_>) = std::mem::take(&mut run).into_iter().unzip();
                        let seen = |c: &&[i32; 2]| {
                            // Par-dessus un voisin bas, la rue est derrière lui.
                            let ahead = (1..=30).filter_map(|d| self.index(step(**c, STEPS[facing], d)));
                            ahead.skip_while(|&i| self.own[i] != NONE).take(5).any(|i| self.street[i])
                        };
                        let street = 2 * cells.iter().filter(seen).count() > cells.len();
                        let first = cells[0][along] as f64;
                        let ends = [first, first + cells.len() as f64].map(|u| {
                            let v = a[1 - along] + (u - a[along]) * slope;
                            if along == 0 { [u, v] } else { [v, u] }
                        });
                        out.push(Front { out: facing, side, cells, over, ends, street });
                    } else {
                        run.clear();
                    }
                }
            }
        }
        out
    }
}

/// Suite de hauteurs ramenée à des paliers : en changer coûte `price`, s'écarter d'un palier coûte l'écart.
fn level(v: &[i32], price: i32) -> Vec<i32> {
    let mut steps = v.to_vec();
    steps.sort_unstable();
    steps.dedup();
    let mut cost = vec![0; steps.len()];
    let mut from: Vec<Vec<usize>> = Vec::with_capacity(v.len());
    for &h in v {
        let best = (0..steps.len()).min_by_key(|&k| cost[k]).unwrap();
        let least = cost[best];
        from.push((0..steps.len()).map(|k| if cost[k] <= least + price { k } else { best }).collect());
        cost = (0..steps.len()).map(|k| cost[k].min(least + price) + (h - steps[k]).abs()).collect();
    }
    let Some(mut k) = (0..steps.len()).min_by_key(|&k| cost[k]) else { return Vec::new() };
    let mut out = vec![0; v.len()];
    for i in (0..v.len()).rev() {
        out[i] = steps[k];
        k = from[i][k];
    }
    out
}

/// Contour débarrassé des décrochements de moins de `slack` blocs (Douglas-Peucker sur un anneau).
fn simplify(ring: &[[f64; 2]], slack: f64) -> Vec<[f64; 2]> {
    fn keep(p: &[[f64; 2]], slack: f64, out: &mut Vec<[f64; 2]>) {
        let (a, b) = (p[0], p[p.len() - 1]);
        let (dx, dz) = (b[0] - a[0], b[1] - a[1]);
        let length = dx.hypot(dz).max(1e-9);
        let off = |q: &[f64; 2]| ((q[0] - a[0]) * dz - (q[1] - a[1]) * dx).abs() / length;
        let far = (1..p.len() - 1).max_by(|&i, &j| off(&p[i]).total_cmp(&off(&p[j])));
        match far.filter(|&i| off(&p[i]) > slack) {
            Some(i) => {
                keep(&p[..=i], slack, out);
                keep(&p[i..], slack, out);
            }
            None => out.push(a),
        }
    }
    if ring.len() < 4 {
        return ring.to_vec();
    }
    // Deux points sûrs d'être des angles : les plus éloignés l'un de l'autre.
    let distance = |i: usize, j: usize| (ring[i][0] - ring[j][0]).hypot(ring[i][1] - ring[j][1]);
    let farthest = |i: usize| (0..ring.len()).max_by(|&a, &b| distance(i, a).total_cmp(&distance(i, b))).unwrap();
    let start = farthest(0);
    let turned: Vec<[f64; 2]> = (0..=ring.len()).map(|k| ring[(start + k) % ring.len()]).collect();
    let split = (farthest(start) + ring.len() - start) % ring.len();
    let mut out = Vec::new();
    keep(&turned[..=split], slack, &mut out);
    keep(&turned[split..], slack, &mut out);
    out
}

/// Lieu dont le bâtiment est en général un monument, d'après la nature que lui donne l'IGN.
pub fn is_landmark(nature: &str) -> bool {
    const KNOWN: [&str; 5] = ["Salle de spectacle", "Musée", "Mairie", "Palais de justice", "Préfecture"];
    KNOWN.iter().any(|k| nature.starts_with(k))
}

/// Édifice qui ne ressemble à aucun autre, d'après la BD TOPO.
fn is_unique(nature: &str, usage: &str) -> bool {
    usage == "Religieux"
        || !matches!(nature, "" | "Indifférenciée" | "Industriel, agricole ou commercial" | "Serre" | "Silo")
}

fn step(c: [i32; 2], s: [i32; 2], k: i32) -> [i32; 2] {
    [c[0] + k * s[0], c[1] + k * s[1]]
}

struct Around<'a> {
    town: &'a Town<'a>,
    eave: &'a HashMap<usize, i32>,
    edge: &'a HashSet<usize>,
    tops: &'a [Option<i32>],
    id: u32,
    smooth: &'a [Block],
}

impl Around<'_> {
    /// Noir derrière une ouverture, sans jamais percer un mur extérieur ni dépasser du toit.
    fn darken(&self, site: &mut Site, c: [i32; 2], y: i32) {
        let Some(i) = self.town.index(c).filter(|&i| self.town.own[i] == self.id && !self.edge.contains(&i)) else {
            return;
        };
        if self.tops[i].is_some_and(|t| y < t) {
            site.put(y, i, DARK);
        }
    }

    fn row(&self, front: &Front, u: i32) -> i32 {
        front.cells[u as usize][if front.out % 2 == 0 { 1 } else { 0 }]
    }

    fn ground(&self, front: &Front, u: i32) -> i32 {
        let c = front.cells[u as usize];
        let level = |c| self.town.index(c).and_then(|i| self.town.columns[i]).map_or(i32::MIN, |c| c.ground);
        level(c).max(level(step(c, STEPS[front.out], 1))).max(front.over[u as usize])
    }

    fn eave(&self, front: &Front, u: i32) -> i32 {
        self.eave[&self.town.index(front.cells[u as usize]).unwrap()]
    }

    /// Module et première colonne pour une ouverture centrée en `x`, large de `wide` blocs.
    fn fit(&self, front: &Front, x: f64, wide: f64) -> (i32, Make) {
        let n = front.cells.len() as i32;
        let pair = |u: i32| u >= 0 && u + 2 <= n && self.row(front, u) == self.row(front, u + 1);
        let edge = x.round() as i32 - 1;
        let centred = (x - x.floor() - 0.5).abs() < 0.25;
        match () {
            _ if wide >= 1.6 && pair(edge) => (edge, Make::Glass),
            _ if !centred && pair(edge) => (edge, Make::Double),
            _ => ((x.floor() as i32).clamp(0, n - 1), Make::Single),
        }
    }

    fn shutter(&self, color: Lab) -> Option<&str> {
        let wood = |b: &&Block| !b.state.contains("iron");
        let gap = |b: &Block| (0..3).map(|k| (b.color[k] - color[k]).powi(2)).sum::<f64>();
        let best = self.town.catalog.trapdoors.iter().filter(wood).min_by(|a, b| gap(a).total_cmp(&gap(b)))?;
        best.state.strip_prefix("minecraft:")?.strip_suffix("_trapdoor")
    }

    /// Façade photographiée : chaque ouverture à sa place, celles d'un même étage au même niveau.
    fn copy(&self, front: &Front, reading: &Reading, pillar: &Block, site: &mut Site) {
        for &(u, y, color) in &reading.paint {
            let i = self.town.index(front.cells[u]).unwrap();
            if let Some(block) = closest(self.smooth, color).filter(|_| y < self.eave(front, u as i32)) {
                if y > self.ground(front, u as i32) - 1 {
                    site.put(y, i, &block.state);
                }
            }
        }
        if std::env::var_os("TERRAGEN_FACADES").is_some() {
            let c = front.cells[front.cells.len() / 2];
            let g = to_geo(step(c, STEPS[front.out], 1)[0] as f64 + 0.5, step(c, STEPS[front.out], 1)[1] as f64 + 0.5);
            let (g, n) = (g.unwrap_or_default(), front.cells.len());
            let (low, high) = (self.ground(front, n as i32 / 2) + 1, self.eave(front, n as i32 / 2) + 1);
            println!("FACADE {:.6}_{:.6}.png {} {} {} {n} {low} {high}", g[1], g[0], c[0], c[1], front.out);
        }
        let mean = |v: [f64; 2]| (v[0] + v[1]) / 2.;
        let level = |v: &mut Vec<f64>| {
            v.sort_by(f64::total_cmp);
            v[v.len() / 2]
        };
        let mut used: HashSet<(i32, i32)> = HashSet::new();
        for h in &reading.holes {
            let row = || reading.holes.iter().filter(|o| (mean(o.y) - mean(h.y)).abs() < 0.7);
            let low = level(&mut row().map(|o| o.y[0]).collect());
            let tall = level(&mut row().map(|o| o.y[1] - o.y[0]).collect());
            // Même travée : même axe d'un étage à l'autre.
            let column = reading.holes.iter().filter(|o| (mean(o.x) - mean(h.x)).abs() < 0.5);
            let x = level(&mut column.map(|o| mean(o.x)).collect());
            let (u, make) = self.fit(front, x, h.x[1] - h.x[0]);
            let from = low.round() as i32;
            let to = from + (tall.round() as i32).clamp(2, 3) - 1;
            let w = if make == Make::Single { 1 } else { 2 };
            // Trop près d'une autre ou du toit : on décale d'un bloc plutôt que de la perdre.
            let n = front.cells.len() as i32;
            let shifts = [(0, 0), (0, -1), (1, 0), (-1, 0), (1, -1), (-1, -1)];
            let place = shifts.into_iter().find_map(|(right, up)| {
                let (u, from, to) = (u + right, from + up, to + up);
                let free = (u - 1..=u + w).all(|v| (from - 1..=to).all(|y| !used.contains(&(v, y))));
                let flat = u >= 0 && u + w <= n && self.row(front, u) == self.row(front, u + w - 1);
                (free && flat && self.open(front, u, w, from, to)).then_some((u, from, to))
            });
            if let Some((u, from, to)) = place {
                (u..u + w).for_each(|v| (from..=to).for_each(|y| _ = used.insert((v, y))));
                let shutters = h.shutters.and_then(|c| self.shutter(c));
                self.window(site, front, &Window { u, from, to, make, shutters }, pillar);
            }
        }
    }

    /// La place est-elle libre : au-dessus du sol, sous le toit, avec du vide derrière ?
    fn open(&self, front: &Front, u: i32, w: i32, from: i32, to: i32) -> bool {
        let back = STEPS[(front.out + 2) % 4];
        let clear = |v: i32| {
            from > self.ground(front, v) && to < self.eave(front, v) && self.hollow(front.cells[v as usize], back) > 0
        };
        to > from && (u..u + w).all(clear)
    }

    /// Façade sur rue sans photo : écartement, taille et volets du voisin le plus proche.
    #[allow(clippy::too_many_arguments)]
    fn imitate(
        &self,
        front: &Front,
        look: &Look,
        storeys: i32,
        floor: &dyn Fn(i32) -> i32,
        door: Option<&str>,
        below: i32,
        pillar: &Block,
        site: &mut Site,
    ) {
        let n = front.cells.len() as i32;
        let pitch = look.pitch.max(if look.shutters.is_some() || look.wide >= 1.6 { 3 } else { 2 });
        let bays = ((n - 2) / pitch).max(1);
        let start = (n - (bays - 1) * pitch) as f64 / 2.;
        for k in 0..storeys {
            // Allège d'un bloc, sauf si l'étage est trop bas.
            let next = floor(k + 1) - 1;
            let from = (floor(k) + 1).min(next - 1).max(floor(k));
            let to = (from + look.height - 1).min(next);
            if to + 1 >= below {
                break;
            }
            for bay in 0..bays {
                let x = start + (bay * pitch) as f64;
                if let Some(kind) = door.filter(|_| k == 0 && bay == bays / 2) {
                    let u = (x.floor() as i32).clamp(0, n - 1);
                    self.door(site, front, u, kind, self.ground(front, u));
                    continue;
                }
                let (u, make) = self.fit(front, x, look.wide);
                let shutters = look.shutters.and_then(|c| self.shutter(c));
                self.window(site, front, &Window { u, from, to, make, shutters }, pillar);
            }
        }
    }

    fn cornice(&self, front: &Front, stairs: &Block, site: &mut Site) {
        let facing = NAMES[(front.out + 2) % 4];
        let state = format!("{}[facing={facing},half=top,shape=straight,waterlogged=false]", stairs.state);
        for u in 0..front.cells.len() as i32 {
            let (y, c) = (self.eave(front, u), step(front.cells[u as usize], STEPS[front.out], 1));
            let high = |i: &usize| self.town.columns[*i].is_some_and(|c| y > c.ground + 2);
            if let Some(i) = self.town.free(c).filter(high) {
                site.put(y, i, &state);
            }
        }
    }

    /// Lucarnes dans le brisis, au rythme des fenêtres, là où le toit monte assez pour les loger.
    fn dormers(
        &self,
        front: &Front,
        look: &Look,
        jamb: &str,
        roof: Option<&Block>,
        top: &dyn Fn(usize) -> i32,
        site: &mut Site,
    ) {
        let n = front.cells.len() as i32;
        // Une lucarne fait trois blocs de large, et il en faut au moins un d'ardoise entre deux.
        let pitch = (1..=3).map(|k| k * look.pitch.max(2)).find(|p| *p >= 4).unwrap_or(4);
        let bays = ((n - 3) / pitch).max(0);
        let start = (n - 1 - (bays - 1) * pitch) / 2;
        let back = STEPS[(front.out + 2) % 4];
        let inside =
            |c: [i32; 2]| self.town.index(c).filter(|&i| self.town.own[i] == self.id && !self.edge.contains(&i));
        for u in (0..bays).map(|k| start + k * pitch).filter(|u| (1..n - 1).contains(u)) {
            let y = self.eave(front, u);
            let straight =
                (u - 1..=u + 1).all(|v| self.row(front, v) == self.row(front, u) && self.eave(front, v) == y);
            let face = [-1, 0, 1].map(|d| inside(step(front.cells[(u + d) as usize], back, 1)));
            let behind = inside(step(front.cells[u as usize], back, 3));
            let ([Some(left), Some(mid), Some(right)], Some(behind)) = (face, behind) else { continue };
            // Le toit doit passer au-dessus trois blocs plus loin, mais pas déjà recouvrir la place.
            if !straight || top(behind) < 2 * (y + 3) || top(mid) > 2 * (y + 4) {
                continue;
            }
            if std::env::var_os("TERRAGEN_FACADES").is_some() {
                println!("LUCARNE {} {}", front.cells[u as usize][0], front.cells[u as usize][1]);
            }
            for h in y + 1..=y + 2 {
                site.put(h, left, jamb);
                site.put(h, right, jamb);
                site.put(h, mid, "minecraft:end_rod[facing=up]");
                if let Some(deep) = inside(step(front.cells[u as usize], back, 2)) {
                    site.put(h, deep, DARK);
                }
            }
            if let Some(roof) = roof {
                for i in [left, mid, right] {
                    site.put(y + 3, i, &format!("{}[type=bottom,waterlogged=false]", roof.state));
                }
            }
        }
    }

    /// Blocs vides derrière le mur, deux au plus.
    fn hollow(&self, c: [i32; 2], back: [i32; 2]) -> usize {
        let inside = |d: &i32| {
            let i = self.town.index(step(c, back, *d));
            i.is_some_and(|i| self.town.own[i] == self.id && self.tops[i].is_some() && !self.edge.contains(&i))
        };
        [1, 2].iter().take_while(|d| inside(d)).count()
    }

    fn door(&self, site: &mut Site, front: &Front, u: i32, kind: &str, ground: i32) {
        let c = front.cells[u as usize];
        let facing = NAMES[(front.out + 2) % 4];
        for (k, half) in ["lower", "upper"].into_iter().enumerate() {
            let y = ground + 1 + k as i32;
            let state =
                format!("minecraft:{kind}_door[facing={facing},half={half},hinge=left,open=false,powered=false]");
            site.put(y, self.town.index(c).unwrap(), &state);
            self.darken(site, step(c, STEPS[(front.out + 2) % 4], 1), y);
        }
    }

    fn window(&self, site: &mut Site, front: &Front, window: &Window, pillar: &Block) {
        let town = self.town;
        let &Window { u, from, to, make, shutters } = window;
        let w = if make == Make::Single { 1 } else { 2 };
        let inward = (front.out + 2) % 4;
        let (out, back, side) = (STEPS[front.out], STEPS[inward], STEPS[front.side]);
        if !self.open(front, u, w, from, to) {
            return;
        }
        for v in u..u + w {
            let c = front.cells[v as usize];
            let i = town.index(c).unwrap();
            let deep = town.index(step(c, back, 1)).unwrap();
            // L'embrasure est sombre aussi, sinon on voit un mur clair de biais.
            for y in from - 1..=to + 1 {
                for d in [-1, 0, 1] {
                    self.darken(site, step(step(c, back, 1), side, d), y);
                }
                self.darken(site, step(c, back, 2), y);
            }
            for y in from..=to {
                match make {
                    Make::Glass => {
                        let mut on = [false; 4];
                        (on[front.side], on[(front.side + 2) % 4]) = (true, true);
                        site.put(y, i, &joined("minecraft:gray_stained_glass_pane", on, "true", "false", ""));
                    }
                    // Un muret haut d'un seul côté mange un demi-bloc : l'ouverture fait un bloc, à cheval sur deux.
                    Make::Double if self.hollow(c, back) > 1 => {
                        let jamb = if v == u { (front.side + 2) % 4 } else { front.side };
                        let on: [bool; 4] = std::array::from_fn(|k| k == jamb);
                        site.put(y, i, &joined(&pillar.state, on, "tall", "none", "up=false,"));
                        site.put(y, deep, &trapdoor("iron", inward, "bottom", true));
                    }
                    // Menuiserie blanche au nu du mur, vitre un bloc derrière, noir au fond.
                    _ => {
                        site.put(y, i, "minecraft:end_rod[facing=up]");
                        if self.hollow(c, back) > 1 {
                            site.put(y, deep, "minecraft:gray_stained_glass");
                        }
                    }
                }
            }
        }
        if let Some(kind) = shutters {
            // Les deux ou aucun, et seulement contre un mur du même rang.
            let place = |v: i32| {
                let beside = step(front.cells[u as usize], side, v - u);
                let flat = v >= 0 && front.cells.get(v as usize) == Some(&beside);
                town.free(step(beside, out, 1)).filter(|_| flat)
            };
            if let (Some(left), Some(right)) = (place(u - 1), place(u + w)) {
                for y in from..=to {
                    site.put(y, left, &trapdoor(kind, front.out, "bottom", true));
                    site.put(y, right, &trapdoor(kind, front.out, "bottom", true));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_steps_are_not_corners() {
        // Rectangle dont un côté est découpé en petits bouts à peine décalés.
        let ring = [[0., 0.], [5., 0.3], [9., -0.2], [14., 0.], [14., 8.], [0., 8.]];
        let mut corners = simplify(&ring, 1.);
        corners.sort_by(|a, b| a[0].total_cmp(&b[0]).then(a[1].total_cmp(&b[1])));
        assert_eq!(corners, [[0., 0.], [0., 8.], [14., 0.], [14., 8.]]);
    }

    #[test]
    fn a_dip_is_not_a_step() {
        let mut v = vec![40; 30];
        v[10..14].fill(34);
        assert_eq!(level(&v, 24), [40; 30]);
        // Deux corps de bâtiment de hauteurs différentes gardent chacun la leur.
        v = [vec![40; 15], vec![30; 15]].concat();
        assert_eq!(level(&v, 24), v);
    }

    #[test]
    fn churches_are_not_flats() {
        assert!(is_unique("Eglise", "Religieux") && is_unique("Monument", "Indifférencié"));
        assert!(!is_unique("Indifférenciée", "Résidentiel") && !is_unique("", ""));
    }

    #[test]
    fn wall_arm_points_to_its_side() {
        let state = joined("a", [false, false, false, true], "tall", "none", "up=false,");
        assert_eq!(state, "a[east=none,north=none,south=none,up=false,waterlogged=false,west=tall]");
    }
}
