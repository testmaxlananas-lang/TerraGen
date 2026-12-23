//! Façades lues sur les photos de rue libres de Panoramax : les vues à 360° sont recalées en comparant leur
//! ligne de toits à celle du LiDAR, puis redressées sur chaque mur.

use crate::ign::{self, Bounds, Raster};
use crate::job::{CancelOnDrop, Outcome, Token};
use crate::net::{self, Kind};
use crate::palette::{Lab, from_srgb};
use crate::{Result, job, par, trace};
use image::RgbImage;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::f64::consts::{PI, TAU};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

/// Pixels par bloc d'une façade redressée.
const PX: usize = 8;
/// Portée de la ligne de toits, en mètres.
const REACH: f64 = 130.;
/// Relief nécessaire autour de la zone, en mètres.
pub const AROUND_ZONE: f64 = REACH + 25.;
const STEP: f64 = 0.5;
/// Hauteur supposée de l'appareil au-dessus du sol.
const EYE: f64 = 2.;
const AROUND: usize = 720;

/// Repère métrique local, x vers l'est, y vers le nord.
#[derive(Clone, Copy)]
struct Frame {
    lon: f64,
    lat: f64,
    kx: f64,
}

impl Frame {
    const KY: f64 = 111_200.;

    fn flat(&self, [lon, lat]: [f64; 2]) -> [f64; 2] {
        [(lon - self.lon) * self.kx, (lat - self.lat) * Self::KY]
    }

    fn geo(&self, [x, y]: [f64; 2]) -> [f64; 2] {
        [self.lon + x / self.kx, self.lat + y / Self::KY]
    }
}

/// Relief échantillonné sur une grille métrique.
struct Relief {
    x0: f64,
    y0: f64,
    w: usize,
    h: usize,
    data: Vec<f32>,
    top: f64,
}

impl Relief {
    fn new(raster: &Raster, frame: &Frame, b: Bounds) -> Self {
        let [x0, y0] = frame.flat([b.lon0, b.lat0]);
        let [x1, y1] = frame.flat([b.lon1, b.lat1]);
        let (w, h) = (((x1 - x0) / STEP) as usize, ((y1 - y0) / STEP) as usize);
        let at = &|k: usize| {
            let g = frame.geo([x0 + ((k % w) as f64 + 0.5) * STEP, y0 + ((k / w) as f64 + 0.5) * STEP]);
            raster.sample(g[0], g[1]).map_or(f32::NAN, |v| v as f32)
        };
        let data = par::map(w * h, at);
        let top = data.iter().fold(f32::MIN, |m, &v| m.max(v)) as f64;
        Relief { x0, y0, w, h, data, top }
    }

    fn at(&self, x: f64, y: f64) -> Option<f64> {
        let (i, j) = ((x - self.x0) / STEP, (y - self.y0) / STEP);
        let inside = i >= 0. && j >= 0. && (i as usize) < self.w && (j as usize) < self.h;
        let v = if inside { self.data[j as usize * self.w + i as usize] } else { f32::NAN };
        (!v.is_nan()).then_some(v as f64)
    }
}

struct Shot {
    /// Encore compressée : une vue ouverte pèse six mégaoctets, et il y en a des centaines.
    file: Vec<u8>,
    at: [f64; 2],
    /// Altitude de l'objectif.
    eye: f64,
    /// Cap du centre de l'image, en radians depuis le nord.
    yaw: f64,
    /// Écart restant avec la ligne de toits du LiDAR, en degrés.
    error: f64,
}

/// Photo décodée et sa dominante.
struct Picture {
    image: RgbImage,
    cast: Lab,
}

pub struct Album {
    frame: Frame,
    shots: Vec<Shot>,
    /// Dernières vues ouvertes, la plus récente à la fin.
    opened: Mutex<Vec<(usize, Arc<Picture>)>>,
    /// Une vue demandée par deux murs à la fois n'est ouverte qu'une fois.
    opening: Vec<Mutex<()>>,
    found: Stats,
    /// Vues redressées, vues retenues, façades sans lecture.
    seen: Mutex<(HashSet<usize>, HashSet<usize>, usize)>,
}

#[derive(Clone)]
/// Mur à lire : ses deux bouts vus au sol, et ses limites en hauteur.
pub struct Wall {
    /// Longitude et latitude, dans le sens des colonnes.
    pub ends: [[f64; 2]; 2],
    /// Point juste devant le milieu du mur, côté rue.
    pub front: [f64; 2],
    /// Longueur en blocs.
    pub length: usize,
    /// Bas et haut du mur, en blocs.
    pub low: i32,
    pub high: i32,
    /// Altitude du bas du bloc 0.
    pub zero: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hole {
    /// En blocs : colonnes depuis le début du mur, hauteurs absolues.
    pub x: [f64; 2],
    pub y: [f64; 2],
    pub shutters: Option<Lab>,
    score: f64,
}

pub struct Reading {
    /// Hauteur, en blocs, à partir de laquelle le mur a été vu.
    pub low: i32,
    pub color: Lab,
    /// Nombre de vues d'accord sur la couleur ; 0 : ne pas s'y fier.
    pub trust: f64,
    /// La couleur est celle d'un mur, pas d'une devanture ou d'un soutènement.
    pub sure: bool,
    /// Assez nette pour en copier les ouvertures.
    pub legible: bool,
    pub holes: Vec<Hole>,
    /// Devantures et enseignes : colonne, hauteur, couleur.
    pub paint: Vec<(usize, i32, Lab)>,
}

fn is_sky(p: [f64; 3]) -> bool {
    let low = p[0].min(p[1]).min(p[2]);
    (low > 150. && p[2] >= p[0] - 6.) || (p[2] > p[0] + 25. && p[2] > 110.)
}

fn is_leaf(p: [f64; 3]) -> bool {
    p[1] > p[0] + 4. && p[1] > p[2] + 12.
}

/// Dominante d'une photo, ramenée à une clarté de 100. Sur 360°, ciel, sol et murs réunis sont
/// presque gris, à peine chauds : le reste vient de l'appareil ou de l'ombre bleue.
fn cast(image: &RgbImage) -> Lab {
    let rows = image.height() * 69 / 100;
    let points = (0..rows).step_by(9).flat_map(|y| (0..image.width()).step_by(9).map(move |x| (x, y)));
    let all: Vec<Lab> = points.map(|(x, y)| from_srgb(image.get_pixel(x, y).0)).collect();
    let mean = middle(&all);
    let part = |k: usize, usual: f64| 100. * (mean[k] - usual) / mean[0].max(25.);
    // Une rue ocre rend la photo chaude sans que l'appareil y soit pour rien : corrigée à moitié.
    let warm = |v: f64| if v > 0. { v / 2. } else { v };
    [0., part(1, 0.).clamp(-2.5, 2.5), warm(part(2, 1.)).clamp(-5., 3.)]
}

/// Teinte à une clarté de 75, pour comparer des murs plus ou moins éclairés.
pub fn tint(c: Lab) -> [f64; 2] {
    [1, 2].map(|k| c[k] * 75. / c[0].max(25.))
}

/// Couleur dominante : la teinte la plus fréquente, là où une médiane mêlerait la brique à l'arbre devant elle.
fn main(pixels: &[Lab]) -> Lab {
    const CELL: f64 = 1.5;
    let cell = |c: &Lab| [1, 2].map(|k| (c[k] / CELL).floor() as i32);
    let mut count: HashMap<[i32; 2], usize> = HashMap::new();
    pixels.iter().for_each(|c| *count.entry(cell(c)).or_default() += 1);
    let around =
        |[a, b]: [i32; 2]| -> usize { (0..9).filter_map(|k| count.get(&[a + k % 3 - 1, b + k / 3 - 1])).sum() };
    let Some(top) = count.keys().copied().max_by_key(|&k| (around(k), k)) else { return [0.; 3] };
    let near = |c: &&Lab| (0..2).all(|k| (cell(c)[k] - top[k]).abs() <= 1);
    middle(&pixels.iter().filter(near).copied().collect::<Vec<_>>())
}

/// Accorde toutes les vues d'un même mur : couleur, et nombre de vues qui la confirment (0 = à ne pas croire).
fn agree(views: &[(Lab, bool)]) -> (Lab, f64) {
    let hue = [0, 1].map(|k| median(views.iter().map(|v| tint(v.0)[k]).collect()));
    let near = |v: &&(Lab, bool)| (tint(v.0)[0] - hue[0]).hypot(tint(v.0)[1] - hue[1]) < 2.5;
    let kept: Vec<_> = views.iter().filter(near).collect();
    let trust: f64 = kept.iter().map(|v| if v.1 { 1. } else { 0.4 }).sum();
    // Le contre-jour assombrit, rien n'éclaircit : on penche vers les vues claires.
    let mut light: Vec<f64> = kept.iter().map(|v| v.0[0]).collect();
    light.sort_by(f64::total_cmp);
    let Some(light) = light.get(light.len() * 6 / 10).copied() else { return (views[0].0, 0.) };
    let (chroma, angle) = (hue[0].hypot(hue[1]), hue[1].atan2(hue[0]).to_degrees());
    // Pierre, brique et enduit vont du rouge brique au jaune : au-delà, bâche, enseigne ou store.
    let needed = match (chroma > 3.5, (25. ..108.).contains(&angle)) {
        (true, false) => 3.,
        _ if chroma > 9. => 1.4,
        _ => 0.7,
    };
    ([light, hue[0] * light / 75., hue[1] * light / 75.], if trust >= needed { trust } else { 0. })
}

fn median(mut v: Vec<f64>) -> f64 {
    if v.is_empty() {
        return 0.;
    }
    let half = v.len() / 2;
    *v.select_nth_unstable_by(half, f64::total_cmp).1
}

/// Médiane des plus clairs, une fois écartés les `skip` pour cent les plus sombres ; à égalité, dans l'ordre reçu.
fn middle_of_light(v: &mut [(Lab, usize)], skip: usize) -> Lab {
    let cut = v.len() * skip / 100;
    if cut < v.len() {
        v.select_nth_unstable_by(cut, |a, b| a.0[0].total_cmp(&b.0[0]).then(a.1.cmp(&b.1)));
    }
    std::array::from_fn(|k| median(v[cut..].iter().map(|c| c.0[k]).collect()))
}

fn middle(v: &[Lab]) -> Lab {
    std::array::from_fn(|k| median(v.iter().map(|c| c[k]).collect()))
}

/// Ce qui sert d'une photo trouvée.
struct Candidate {
    place: [f64; 2],
    heading: Option<f64>,
    day: String,
    url: Option<String>,
}

impl Candidate {
    /// Vues à 360° seulement, avec leur identifiant.
    fn read(f: &Value) -> Option<(String, Candidate)> {
        let p = &f["properties"];
        if p["pers:interior_orientation"]["field_of_view"].as_f64() != Some(360.) {
            return None;
        }
        let c = &f["geometry"]["coordinates"];
        let candidate = Candidate {
            place: [c[0].as_f64().unwrap_or(0.), c[1].as_f64().unwrap_or(0.)],
            heading: p["view:azimuth"].as_f64(),
            day: p["datetime"].as_str().and_then(|d| d.get(..10)).unwrap_or("").to_string(),
            url: f["assets"]["sd"]["href"].as_str().map(str::to_string),
        };
        Some((f["id"].as_str().unwrap_or("").to_string(), candidate))
    }
}

/// Vues à 360° de l'emprise, coupée en quatre là où le serveur n'a pas tout donné.
fn search(b: Bounds) -> Result<Found> {
    const PAGE: usize = 500;
    let mut out = HashMap::new();
    let mut areas = vec![b];
    for depth in 0.. {
        // Par niveau : les quarts se demandent ensemble, au rythme que `net` accorde au serveur.
        let pages = par::each_on(4, areas.len(), &|k| -> Result<(usize, Vec<(String, Candidate)>)> {
            let b = areas[k];
            let url = format!(
                "https://api.panoramax.xyz/api/search?bbox={:.6},{:.6},{:.6},{:.6}&limit={PAGE}",
                b.lon0, b.lat0, b.lon1, b.lat1
            );
            let mut json: Value = serde_json::from_slice(&net::fetch(&url, Kind::Json)?)?;
            // Réduite aussitôt : la fiche complète de chaque photo pèse des dizaines de kilo-octets.
            match json["features"].take() {
                Value::Array(found) => Ok((found.len(), found.iter().filter_map(Candidate::read).collect())),
                _ => Err("réponse Panoramax illisible".into()),
            }
        });
        let mut next = Vec::new();
        for (b, found) in areas.iter().zip(pages) {
            let (count, found) = found?;
            if count >= PAGE && depth < 9 {
                let (lon, lat) = ((b.lon0 + b.lon1) / 2., (b.lat0 + b.lat1) / 2.);
                for (lon0, lon1) in [(b.lon0, lon), (lon, b.lon1)] {
                    next.extend([(b.lat0, lat), (lat, b.lat1)].map(|(lat0, lat1)| Bounds { lon0, lat0, lon1, lat1 }));
                }
                continue;
            }
            out.extend(found);
        }
        if next.is_empty() {
            break;
        }
        areas = next;
    }
    Ok(out)
}

/// Hauteur de la ligne de toits dans chaque direction de la photo, en degrés.
fn skyline(image: &RgbImage) -> Vec<f64> {
    let (w, h) = (image.width() as usize, image.height() as usize);
    let (cw, ch) = ((w / AROUND).max(1), (h / 360).max(1));
    let mean = |c: usize, r: usize| {
        let mut sum = [0.; 3];
        for y in r * h / 360..(r * h / 360 + ch).min(h) {
            for x in c * w / AROUND..(c * w / AROUND + cw).min(w) {
                let p = image.get_pixel(x as u32, y as u32).0;
                (0..3).for_each(|k| sum[k] += p[k] as f64);
            }
        }
        sum.map(|s| s / (cw * ch) as f64)
    };
    let row = |c| (5..200).find(|&r| !is_sky(mean(c, r))).unwrap_or(200);
    (0..AROUND).map(|c| (90. - row(c) as f64 / 2.).clamp(-5., 80.)).collect()
}

/// Points lus d'affilée le long d'une direction. Ils tiennent à `AROUND_MID` cases du milieu du tronçon.
const BLOCK: usize = 8;
const AROUND_MID: usize = BLOCK / 2;

/// Ce que l'appareil voit autour de lui, d'après le LiDAR.
struct Horizon<'a> {
    surface: &'a Relief,
    soil: &'a Relief,
    /// Plus haut point à `AROUND_MID` cases de chaque case, avec cette même marge tout autour.
    tops: Vec<f32>,
    wide: usize,
    /// Sinus et cosinus de chaque direction.
    ways: Vec<(f64, f64)>,
}

impl<'a> Horizon<'a> {
    fn new(surface: &'a Relief, soil: &'a Relief) -> Self {
        let span = 2 * AROUND_MID;
        let (wide, long) = (surface.w + span, surface.h + span);
        // En ligne puis en colonne ; `max` ignore les cases sans donnée.
        let mut rows = vec![f32::MIN; wide * surface.h];
        for (row, data) in rows.chunks_exact_mut(wide).zip(surface.data.chunks_exact(surface.w.max(1))) {
            for shift in 0..=span {
                row[shift..].iter_mut().zip(data).for_each(|(top, &v)| *top = top.max(v));
            }
        }
        let mut tops = vec![f32::MIN; wide * long];
        for (j, top) in tops.chunks_exact_mut(wide).enumerate() {
            for y in j.saturating_sub(span)..(j + 1).min(surface.h) {
                top.iter_mut().zip(&rows[y * wide..]).for_each(|(top, &v)| *top = top.max(v));
            }
        }
        let ways = (0..AROUND).map(|k| (k as f64 / AROUND as f64 * TAU).sin_cos()).collect();
        Horizon { surface, soil, tops, wide, ways }
    }

    /// Aucun relief lu dans un tronçon centré sur ce point n'est plus haut que cela.
    fn top(&self, x: f64, y: f64) -> Option<f64> {
        let cell = |v: f64, from: f64| (v - from) / STEP + AROUND_MID as f64;
        let (i, j) = (cell(x, self.surface.x0), cell(y, self.surface.y0));
        if i < 0. || j < 0. || i as usize >= self.wide {
            return None;
        }
        self.tops.get(j as usize * self.wide + i as usize).filter(|v| **v > f32::MIN).map(|&v| v as f64)
    }

    /// Hauteur de la ligne de toits dans chaque direction, en degrés, vue du sol en `p`.
    fn roofs(&self, p: [f64; 2]) -> Option<Vec<f64>> {
        const LAST: usize = (REACH / STEP) as usize;
        const { assert!((LAST - 4).is_multiple_of(BLOCK)) };
        let eye = self.soil.at(p[0], p[1])? + EYE;
        let above = self.surface.top - eye;
        // Tronçon du plus haut point de la direction précédente : lu d'abord, il écarte presque tous les autres.
        // La réponse est un maximum, l'ordre des lectures n'y change rien.
        let mut first = None;
        let toward = |&(sin, cos): &(f64, f64)| {
            let mut slope = -0.1f64;
            let mut highest = first;
            let mut read = |from: usize, slope: &mut f64| {
                for s in from..from + BLOCK {
                    let r = s as f64 * STEP;
                    if let Some(h) = self.surface.at(p[0] + sin * r, p[1] + cos * r) {
                        let rise = (h - eye) / r;
                        if rise > *slope {
                            *slope = rise;
                            highest = Some(from);
                        }
                    }
                }
            };
            first.iter().for_each(|&from| read(from, &mut slope));
            for from in (4..LAST).step_by(BLOCK) {
                let near = from as f64 * STEP;
                // Plus loin, même le point le plus haut du secteur ne dépasserait plus : inutile de continuer.
                if above / if above > 0. { near } else { REACH } <= slope {
                    break;
                }
                if first == Some(from) {
                    continue;
                }
                // Si le plus haut point des environs du tronçon ne dépasse pas, aucun des siens non plus.
                let mid = (from as f64 + (BLOCK - 1) as f64 / 2.) * STEP;
                let Some(top) = self.top(p[0] + sin * mid, p[1] + cos * mid) else { continue };
                let rise = top - eye;
                if rise / if rise > 0. { near } else { (from + BLOCK - 1) as f64 * STEP } > slope {
                    read(from, &mut slope);
                }
            }
            first = highest;
            slope.atan().to_degrees().clamp(-5., 80.)
        };
        Some(self.ways.iter().map(toward).collect())
    }
}

/// Cap et position qui font coïncider les toits de la photo et ceux du LiDAR, et l'écart restant.
/// À écart égal, la première position puis le premier cap l'emportent, quel que soit l'ordre des essais.
fn align(seen: &[f64], at: [f64; 2], heading: f64, horizon: &Horizon) -> Option<([f64; 2], f64, f64)> {
    let shift = |k: usize| [(k % 5) as f64 * 2. - 4., (k / 5) as f64 * 2. - 4.];
    let far = |k: usize| shift(k)[0].hypot(shift(k)[1]);
    // Au plus près de la position et du cap annoncés d'abord : une bonne réponse tôt écarte vite les autres.
    let mut places: Vec<usize> = (0..25).collect();
    places.sort_by(|a, b| far(*a).total_cmp(&far(*b)));
    let mut turns: Vec<i32> = (-60..=60).collect();
    turns.sort_by_key(|t| t.abs());
    let mut best: Option<([f64; 2], f64, f64)> = None;
    let mut rank = (0, 0);
    for k in places {
        let p = [at[0] + shift(k)[0], at[1] + shift(k)[1]];
        let Some(mut roofs) = horizon.roofs(p) else { continue };
        // Deux tours à la suite : chaque cap est une simple tranche.
        roofs.extend_from_within(..);
        let penalty = 0.05 * far(k);
        for &turn in &turns {
            let start = ((heading + turn as f64) * 2.).round() as i64;
            let from = (start - AROUND as i64 / 2).rem_euclid(AROUND as i64) as usize;
            let model = &roofs[from..from + AROUND];
            // Somme rapide, à un milliardième près : elle ne sert qu'à écarter les caps franchement moins bons.
            let mut rough = [0.; 8];
            let worse = best.is_some_and(|b| {
                let limit = (b.2 - penalty) * AROUND as f64 + 1e-6;
                model.chunks_exact(48).zip(seen.chunks_exact(48)).any(|(m, s)| {
                    for (m, s) in m.chunks_exact(8).zip(s.chunks_exact(8)) {
                        (0..8).for_each(|i| rough[i] += (m[i] - s[i]).abs().min(12.));
                    }
                    rough.iter().sum::<f64>() > limit
                })
            });
            if worse {
                continue;
            }
            let sum = model.iter().zip(seen).fold(0., |sum, (m, s)| sum + (m - s).abs().min(12.));
            let error = sum / AROUND as f64 + penalty;
            if best.is_none_or(|b| error < b.2 || (error == b.2 && (k, turn) < rank)) {
                best = Some((p, start as f64 / 2., error));
                rank = (k, turn);
            }
        }
    }
    best
}

/// Parcours des photos, du catalogue aux façades. Un échec n'est jamais compté comme un recalage.
#[derive(Clone, Default, Debug)]
pub struct Stats {
    pub discovered: usize,
    pub eligible: usize,
    pub downloaded: usize,
    pub decoded: usize,
    pub aligned: usize,
    pub accepted: usize,
    /// Redressées pour au moins un mur, puis retenues pour l'un d'eux.
    pub selected: usize,
    pub used: usize,
    /// Façades sans lecture possible.
    pub unread: usize,
    pub missed: BTreeMap<&'static str, usize>,
}

impl std::fmt::Display for Stats {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(
            f,
            "{} photos trouvées, {} à portée, {} téléchargées, {} ouvertes, {} comparées aux toits, {} recalées, \
             {} regardées, {} utiles ; {} façades sans lecture",
            self.discovered,
            self.eligible,
            self.downloaded,
            self.decoded,
            self.aligned,
            self.accepted,
            self.selected,
            self.used,
            self.unread
        )?;
        self.missed.iter().try_for_each(|(why, n)| write!(f, " ; {n} {why}"))
    }
}

/// Avancement : photos traitées, photos à traiter, dont recalées, dont perdues.
pub type Tally<'a> = &'a (dyn Fn(usize, usize, usize, usize) + Sync);

const LOST: &str = "non téléchargées";

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Photo lue mais pas encore recalée.
struct Sight {
    file: Vec<u8>,
    roofs: Vec<f64>,
    place: [f64; 2],
    heading: f64,
}

type Found = HashMap<String, Candidate>;
type Task<T> = JoinHandle<Outcome<T>>;

fn apart<T: Send + 'static>(token: Token, work: impl FnOnce() -> Result<T> + Send + 'static) -> Task<T> {
    std::thread::spawn(move || job::run(token, work))
}

fn collect<T>(task: Task<T>) -> Result<T> {
    match task.join() {
        Ok(Outcome::Completed(value)) => Ok(value),
        Ok(Outcome::Failed(e)) => Err(e.into()),
        _ => {
            job::check();
            Err("interrompu".into())
        }
    }
}

/// Recherche des photos, lancée avant même que les bâtiments soient placés.
/// Tout s'arrête si on l'abandonne.
pub struct Early {
    frame: Frame,
    wide: Bounds,
    found: Task<Found>,
    stop: CancelOnDrop,
}

impl Early {
    pub fn start(zone: Bounds) -> Early {
        let lat = (zone.lat0 + zone.lat1) / 2.;
        let frame = Frame { lon: (zone.lon0 + zone.lon1) / 2., lat, kx: 111_320. * lat.to_radians().cos() };
        let grow = |m: f64| {
            let (dx, dy) = (m / frame.kx, m / Frame::KY);
            Bounds { lon0: zone.lon0 - dx, lat0: zone.lat0 - dy, lon1: zone.lon1 + dx, lat1: zone.lat1 + dy }
        };
        let (near, wide) = (grow(20.), grow(AROUND_ZONE));
        let stop = CancelOnDrop(Token::child());
        let found = apart(stop.0.clone(), move || trace::time("photos : recherche", || search(near)));
        Early { frame, wide, found, stop }
    }
}

impl Album {
    /// Télécharge et recale les photos ; `None` s'il n'y en a pas dans le secteur.
    /// Seules comptent celles que `useful` accepte, d'après leur position.
    /// `mns` et `mnt` couvrent la zone et `AROUND_ZONE` mètres autour.
    pub fn open(
        early: Early,
        [mns, mnt]: [&Raster; 2],
        useful: &dyn Fn([f64; 2]) -> bool,
        progress: Tally,
    ) -> Result<Option<Self>> {
        let Early { frame, wide, found, stop: _stop } = early;
        let found = collect(found)?;
        // Une photo tous les quelques mètres suffit, mais on garde plusieurs passages : pluie, nuit, arbres.
        let mut ids: Vec<&String> = found.keys().collect();
        ids.sort();
        let mut kept: HashMap<(i64, i64, &str), &Candidate> = HashMap::new();
        for f in ids.iter().map(|id| &found[*id]) {
            // Sans position, elle est au large de l'Afrique : jamais utile.
            if !useful(f.place) {
                continue;
            }
            let p = frame.flat(f.place);
            kept.entry(((p[0] / 3.).floor() as i64, (p[1] / 3.).floor() as i64, f.day.as_str())).or_insert(f);
        }
        let mut list: Vec<_> = kept.into_iter().collect();
        list.sort_by_key(|(k, _)| *k);
        if list.is_empty() {
            return Ok(None);
        }

        let land: OnceLock<std::result::Result<[Relief; 2], String>> = OnceLock::new();
        let horizon: OnceLock<Horizon> = OnceLock::new();
        let ready = || {
            let [surface, soil] = land.get()?.as_ref().ok()?;
            Some(horizon.get_or_init(|| Horizon::new(surface, soil)))
        };
        let steps: [AtomicUsize; 4] = std::array::from_fn(|_| AtomicUsize::new(0));
        let pass = |k: usize| steps[k].fetch_add(1, Ordering::Relaxed);
        let look = |f: &Candidate| -> std::result::Result<Sight, &'static str> {
            let heading = f.heading.ok_or("sans cap")?;
            let url = f.url.as_deref().ok_or("sans image")?;
            let file = trace::time("photos : lecture ou téléchargement", || net::fetch(url, Kind::Image));
            let file = file.map_err(|_| LOST)?;
            pass(0);
            let image = trace::time("photos : décodage", || image::load_from_memory(&file));
            let image = image.map_err(|_| "illisibles")?.to_rgb8();
            pass(1);
            let roofs = trace::time("photos : ligne de toits", || skyline(&image));
            Ok(Sight { file, roofs, place: frame.flat(f.place), heading })
        };
        let settle = |s: Sight, horizon: &Horizon| -> std::result::Result<Shot, &'static str> {
            let found = trace::time("photos : recalage", || align(&s.roofs, s.place, s.heading, horizon));
            let (at, yaw, error) = found.ok_or("hors du LiDAR")?;
            let eye = horizon.soil.at(at[0], at[1]).ok_or("hors du LiDAR")? + EYE;
            pass(2);
            if error >= 7. {
                return Err("au recalage incertain, écartées");
            }
            pass(3);
            Ok(Shot { file: s.file, at, eye, yaw: yaw.to_radians(), error })
        };
        // Une file par serveur : le plus lent ne retient pas les photos des autres.
        let mut queues: BTreeMap<&str, (AtomicUsize, Vec<usize>)> = BTreeMap::new();
        for (k, (_, f)) in list.iter().enumerate() {
            queues.entry(net::host_of(f.url.as_deref().unwrap_or(""))).or_default().1.push(k);
        }
        let (done, lost) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let tell = || {
            let count = |n: &AtomicUsize| n.load(Ordering::Relaxed);
            progress(count(&done), list.len(), count(&steps[3]), count(&lost));
        };
        let work = |(next, queue): &(AtomicUsize, Vec<usize>)| {
            let mut out = Vec::new();
            // Photos déjà lues, que le relief n'a pas encore permis de recaler.
            let mut waiting: Vec<(usize, Sight)> = Vec::new();
            let mut left = true;
            while left || !waiting.is_empty() {
                job::check();
                if land.get().is_some_and(|l| l.is_err()) {
                    break;
                }
                if let Some(horizon) = ready() {
                    for (k, sight) in waiting.drain(..) {
                        job::check();
                        out.push((k, settle(sight, horizon)));
                        tell();
                    }
                } else if !left {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let k = if left { queue.get(next.fetch_add(1, Ordering::Relaxed)) } else { None };
                let Some(&k) = k else {
                    left = false;
                    continue;
                };
                match look(list[k].1) {
                    Ok(sight) => waiting.push((k, sight)),
                    Err(why) => {
                        lost.fetch_add((why == LOST) as usize, Ordering::Relaxed);
                        out.push((k, Err(why)));
                    }
                }
                done.fetch_add(1, Ordering::Relaxed);
                tell();
            }
            out
        };
        let mut shots: Vec<(usize, std::result::Result<Shot, &str>)> = std::thread::scope(|s| {
            par::spawn(s, || {
                let made = job::run(Token::child(), || {
                    let grids = || [Relief::new(mns, &frame, wide), Relief::new(mnt, &frame, wide)];
                    Ok(trace::time("photos : grilles", grids))
                });
                // Toujours renseigné, même en cas d'échec : les autres fils l'attendent.
                let _ = land.set(match made {
                    Outcome::Completed(grids) => Ok(grids),
                    Outcome::Cancelled => Err("annulé".into()),
                    Outcome::Failed(e) => Err(e),
                });
            });
            // Surtout de l'attente : au moins de quoi occuper toutes les places que le serveur accorde.
            let workers = |q| (0..par::threads().max(8)).map(move |_| q);
            let work = &work;
            let all: Vec<_> = queues.values().flat_map(workers).map(|q| par::spawn(s, move || work(q))).collect();
            all.into_iter().flat_map(par::join).collect()
        });
        job::check();
        if let Some(Err(e)) = land.get() {
            return Err(e.as_str().into());
        }
        shots.sort_by_key(|s| s.0);
        let [downloaded, decoded, aligned, accepted] = steps.map(AtomicUsize::into_inner);
        let (discovered, eligible) = (found.len(), list.len());
        let mut stats = Stats { discovered, eligible, downloaded, decoded, aligned, accepted, ..Default::default() };
        let mut kept = Vec::with_capacity(accepted);
        for (_, shot) in shots {
            match shot {
                Ok(shot) => kept.push(shot),
                Err(why) => *stats.missed.entry(why).or_default() += 1,
            }
        }
        let opening = kept.iter().map(|_| Mutex::default()).collect();
        Ok(Some(Album { frame, shots: kept, opened: Mutex::default(), opening, found: stats, seen: Mutex::default() }))
    }

    pub fn len(&self) -> usize {
        self.shots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.shots.is_empty()
    }

    /// Photos qu'aucun essai n'a pu télécharger : une nouvelle génération les redemandera.
    pub fn lost(&self) -> usize {
        self.found.missed.get(LOST).copied().unwrap_or(0)
    }

    pub fn stats(&self) -> Stats {
        let seen = locked(&self.seen);
        Stats { selected: seen.0.len(), used: seen.1.len(), unread: seen.2, ..self.found.clone() }
    }

    fn image(&self, k: usize) -> Option<Arc<Picture>> {
        const KEPT: usize = 40;
        let recent = || {
            let mut opened = locked(&self.opened);
            let i = opened.iter().position(|o| o.0 == k)?;
            let entry = opened.remove(i);
            let image = entry.1.clone();
            opened.push(entry);
            Some(image)
        };
        if let Some(image) = recent() {
            return Some(image);
        }
        // Seuls attendent les murs qui veulent cette vue-là.
        let _turn = locked(&self.opening[k]);
        if let Some(image) = recent() {
            return Some(image);
        }
        let open = || image::load_from_memory(&self.shots[k].file);
        let image = trace::time("façades : redécodage", open).ok()?.to_rgb8();
        let cast = cast(&image);
        let image = Arc::new(Picture { image, cast });
        let mut opened = locked(&self.opened);
        opened.push((k, image.clone()));
        if opened.len() > KEPT {
            opened.remove(0);
        }
        Some(image)
    }

    /// Meilleure lecture du mur ; `shown` donne la hauteur, en blocs, à partir de laquelle un point du mur se voit
    /// depuis un appareil placé là, à cette altitude.
    pub fn read(&self, wall: &Wall, shown: &dyn Fn([f64; 2], [f64; 2], f64) -> f64) -> Option<Reading> {
        let [a, b] = wall.ends.map(|p| self.frame.flat(p));
        let front = self.frame.flat(wall.front);
        let mid = [(a[0] + b[0]) / 2., (a[1] + b[1]) / 2.];
        let length = (b[0] - a[0]).hypot(b[1] - a[1]);
        let along = [(b[0] - a[0]) / length, (b[1] - a[1]) / length];
        let mut out = [along[1], -along[0]];
        if (front[0] - mid[0]) * out[0] + (front[1] - mid[1]) * out[1] < 0. {
            out = out.map(|v| -v);
        }
        let mut near: Vec<(f64, usize)> = self
            .shots
            .iter()
            .enumerate()
            .filter_map(|(k, s)| {
                let d = [s.at[0] - mid[0], s.at[1] - mid[1]];
                let (far, side) = (d[0] * out[0] + d[1] * out[1], (d[0] * along[0] + d[1] * along[1]).abs());
                let good = (2.5..24.).contains(&far) && side < length / 2. + 0.8 * far;
                good.then_some(((far - 9.).abs() + (side - length / 4.).max(0.) + s.error, k))
            })
            .collect();
        near.sort_by(|a, b| a.0.total_cmp(&b.0));
        // Un petit bâtiment devant ne cache que le bas : on lit ce qui dépasse, s'il en reste au moins deux étages.
        let part = |k: usize| -> Option<Wall> {
            let shot = &self.shots[k];
            let low = shown(wall.front, self.frame.geo(shot.at), shot.eye).max(wall.low as f64).ceil();
            let left = wall.high as f64 - low;
            let enough = low <= wall.low as f64 + 0.5 || left >= 6. && left >= 0.35 * (wall.high - wall.low) as f64;
            enough.then(|| Wall { low: low as i32, ..wall.clone() })
        };
        let seen = near.iter().filter_map(|&(_, k)| Some((k, part(k)?))).take(6);
        let flatten = |(k, part): (usize, Wall)| {
            job::check();
            let image = self.image(k)?;
            trace::time("façades : redressement", || Facade::new(k, &self.shots[k], &image, part, a, b))
        };
        let mut views: Vec<Facade> = seen.filter_map(flatten).collect();
        views.sort_by(|a, b| a.doubt.total_cmp(&b.doubt));
        // La plus sûre qui soit lisible ; à fiabilité voisine, celle où l'on voit le plus d'ouvertures.
        let mut best: Option<(f64, usize, Reading)> = None;
        let mut colors = Vec::new();
        for (k, view) in views.iter().enumerate() {
            let Some(mut reading) = trace::time("façades : lecture", || view.read()) else { continue };
            if std::env::var_os("TERRAGEN_FACADES").is_some() {
                let c = reading.color;
                println!(
                    "VUE {:.6}_{:.6} {} {:.2} {:.2} {:.2} {:.2} {} {}",
                    wall.front[1],
                    wall.front[0],
                    view.shot,
                    c[0],
                    c[1],
                    c[2],
                    view.doubt,
                    reading.legible,
                    reading.sure
                );
            }
            colors.push((reading.color, reading.legible));
            let cut = (view.wall.low - wall.low) as f64 / (wall.high - wall.low) as f64;
            reading.low = view.wall.low;
            let value = 0.05 * reading.holes.len().min(8) as f64 + if reading.legible { 1. } else { 0. }
                - view.doubt
                - 0.6 * cut;
            if best.as_ref().is_none_or(|b| value > b.0) {
                best = Some((value, k, reading));
            }
        }
        let mut tally = locked(&self.seen);
        tally.0.extend(views.iter().map(|v| v.shot));
        match &best {
            Some(b) => _ = tally.1.insert(views[b.1].shot),
            None => tally.2 += 1,
        }
        drop(tally);
        // Les ouvertures viennent de la meilleure vue, la couleur de toutes.
        if let Some((_, _, reading)) = &mut best {
            (reading.color, reading.trust) = agree(&colors);
        }
        // Contrôle à l'œil : `TERRAGEN_FACADES=dossier` garde chaque façade redressée et ce qui y a été lu.
        if let Some((folder, view)) =
            std::env::var_os("TERRAGEN_FACADES").zip(views.get(best.as_ref().map_or(0, |b| b.1)))
        {
            let name = format!("{:.6}_{:.6}.png", wall.front[1], wall.front[0]);
            let _ = view.sketch(best.as_ref().map(|b| &b.2)).save(std::path::Path::new(&folder).join(name));
        }
        best.map(|b| b.2)
    }
}

/// Mur redressé, première ligne en haut.
struct Facade {
    /// Partie du mur que cette photo voit.
    wall: Wall,
    /// Rang de la photo dans l'album.
    shot: usize,
    w: usize,
    h: usize,
    pixels: Vec<Lab>,
    leaf: Vec<bool>,
    doubt: f64,
}

/// Rangs lus au-dessus du mur.
const ABOVE: usize = 2;

impl Facade {
    fn new(
        rank: usize,
        shot: &Shot,
        Picture { image, cast }: &Picture,
        wall: Wall,
        a: [f64; 2],
        b: [f64; 2],
    ) -> Option<Self> {
        let (w, h) = (wall.length * PX, ((wall.high - wall.low) as usize + ABOVE) * PX);
        let (iw, ih) = (image.width() as f64, image.height() as f64);
        let mut raw = Vec::with_capacity(w * h);
        // Deux points par pixel et par rangée : colonne de la photo et distance ne dépendent pas de la hauteur.
        let across: Vec<(u32, f64)> = (0..2 * w)
            .map(|k| {
                let t = ((k / 2) as f64 + 0.25 + 0.5 * (k % 2) as f64) / w as f64;
                let d = [a[0] + (b[0] - a[0]) * t - shot.at[0], a[1] + (b[1] - a[1]) * t - shot.at[1]];
                let x = ((d[0].atan2(d[1]) - shot.yaw) / TAU + 0.5).rem_euclid(1.) * iw;
                ((x as u32).min(iw as u32 - 1), d[0].hypot(d[1]))
            })
            .collect();
        for r in 0..h {
            let up = wall.zero + (wall.high + ABOVE as i32) as f64 - (r as f64 + 0.5) / PX as f64 - shot.eye;
            for c in 0..w {
                // Moyenne de quatre points par pixel.
                let mut sum = [0.; 3];
                for q in 0..4 {
                    let (x, far) = across[2 * c + q % 2];
                    let up = up + (0.25 - 0.5 * (q / 2) as f64) / PX as f64;
                    let y = (0.5 - up.atan2(far) / PI) * ih;
                    let p = image.get_pixel(x, (y as u32).min(ih as u32 - 1)).0;
                    (0..3).for_each(|k| sum[k] += p[k] as f64 / 4.);
                }
                raw.push(sum);
            }
        }
        // Un mur bien recalé ne contient ni ciel ni feuillage.
        let share = |rows: std::ops::Range<usize>, test: fn([f64; 3]) -> bool| {
            let part = &raw[rows.start * w..rows.end * w];
            part.iter().filter(|p| test(**p)).count() as f64 / part.len().max(1) as f64
        };
        let body = (ABOVE * PX + PX / 2)..h - PX;
        // Un mur blanc ressemble à un ciel gris : seul compte ce qui est vraiment brûlé ou bleu.
        let burnt = |p: [f64; 3]| p[0].min(p[1]).min(p[2]) > 215. || (p[2] > p[0] + 8. && p[2] > 150.);
        let (sky, leaf) = (share(body.clone(), burnt), share(body, is_leaf));
        if sky > 0.12 || leaf > 0.25 {
            return None;
        }
        let above = share(0..PX, is_sky);
        let doubt = 3. * sky + 1.5 * leaf + shot.error / 12. - 0.5 * above;
        let mut pixels: Vec<Lab> = raw.iter().map(|p| from_srgb(p.map(|v| v as u8))).collect();
        pixels.iter_mut().for_each(|c| *c = [c[0], c[1] - cast[1] * c[0] / 100., c[2] - cast[2] * c[0] / 100.]);
        // Huisseries et volets blancs, le plus clair du mur, servent de blanc : la photo est souvent sous-exposée.
        let mut light: Vec<(Lab, usize)> = pixels[ABOVE * PX * w..].iter().copied().zip(0..).collect();
        let white = middle_of_light(&mut light, 95);
        let gain = (93. / white[0]).clamp(1., 1.3);
        // Par temps couvert l'ombre bleuit : on retire ce voile, jamais une teinte chaude.
        let veil = white[2].clamp(-4., 0.);
        pixels.iter_mut().for_each(|c| *c = [c[0] * gain, c[1] * gain, (c[2] - veil) * gain]);
        Some(Facade { wall, shot: rank, w, h, pixels, leaf: raw.iter().map(|p| is_leaf(*p)).collect(), doubt })
    }

    /// Façade redressée, ouvertures encadrées, couleur retenue en bas (noire si la lecture est refusée).
    fn sketch(&self, read: Option<&Reading>) -> RgbImage {
        let wall = &self.wall;
        let mut out = RgbImage::from_fn(self.w as u32, self.h as u32 + 8, |x, y| {
            let base = read.map_or([0.; 3], |r| r.color);
            let painted = |r: &Reading| {
                let y = wall.high + ABOVE as i32 - 1 - y as i32 / PX as i32;
                r.paint.iter().find(|p| p.0 == x as usize / PX && p.1 == y).map(|p| p.2)
            };
            let c = if y as usize >= self.h {
                base
            } else if x % 4 < 2 && y % 4 < 2 {
                read.and_then(painted).unwrap_or(self.at(x as usize, y as usize))
            } else {
                self.at(x as usize, y as usize)
            };
            image::Rgb(crate::palette::to_srgb(c))
        });
        for h in read.iter().flat_map(|r| &r.holes) {
            let x = h.x.map(|v| (v * PX as f64) as u32);
            let y = [h.y[1], h.y[0]].map(|v| (((wall.high + ABOVE as i32) as f64 - v) * PX as f64) as u32);
            let color = image::Rgb(if h.shutters.is_some() { [0, 255, 255] } else { [255, 0, 255] });
            (x[0]..x[1]).for_each(|c| y.iter().for_each(|r| out.put_pixel(c, (*r).min(self.h as u32 - 1), color)));
            (y[0]..y[1]).for_each(|r| x.iter().for_each(|c| out.put_pixel((*c).min(self.w as u32 - 1), r, color)));
        }
        out
    }

    fn at(&self, x: usize, y: usize) -> Lab {
        self.pixels[y * self.w + x]
    }

    /// Pixels d'un rectangle, rogné aux bords.
    fn part(&self, x: [i64; 2], y: [i64; 2]) -> Vec<Lab> {
        let cut = |v: i64, max: usize| v.clamp(0, max as i64) as usize;
        (cut(y[0], self.h)..cut(y[1], self.h))
            .flat_map(|r| (cut(x[0], self.w)..cut(x[1], self.w)).map(move |c| (c, r)))
            .map(|(c, r)| self.at(c, r))
            .collect()
    }

    fn read(&self) -> Option<Reading> {
        let wall = &self.wall;
        let (w, h) = (self.w, self.h);
        // Teinte locale du mur : médiane des plus clairs à moins de 1,75 bloc, sans ciel ni feuilles.
        const CELL: usize = 4;
        let roof = ABOVE * PX;
        let mut local = vec![[0.; 3]; w.div_ceil(CELL) * h.div_ceil(CELL)];
        let mut near = Vec::new();
        for (k, value) in local.iter_mut().enumerate() {
            let (x, y) = ((k % w.div_ceil(CELL)) * CELL, (k / w.div_ceil(CELL)) * CELL);
            let y = y.max(roof);
            near.clear();
            for r in (y.saturating_sub(14).max(roof)..(y + 15).min(h)).step_by(2) {
                for c in (x.saturating_sub(14)..(x + 15).min(w)).step_by(2) {
                    if !self.leaf[r * w + c] {
                        near.push((self.at(c, r), near.len()));
                    }
                }
            }
            if near.is_empty() {
                near.push((self.at(x, y), 0));
            }
            *value = middle_of_light(&mut near, 35);
        }
        let around = |x: usize, y: usize| local[y / CELL * w.div_ceil(CELL) + x / CELL];
        let dark: Vec<f64> =
            (0..w * h).map(|i| ((around(i % w, i / w)[0] - self.pixels[i][0] - 5.) / 15.).clamp(0., 1.)).collect();

        // Couleur du mur : hors des ouvertures, et au-dessus des boutiques s'il y a des étages.
        let floor = h.saturating_sub(4 * PX).max(h / 2);
        let plain: Vec<Lab> =
            (roof * w..floor * w).filter(|&i| dark[i] < 0.2 && !self.leaf[i]).map(|i| self.pixels[i]).collect();
        let color = middle(&plain);
        let even = plain.iter().filter(|c| (c[0] - color[0]).abs() < 12.).count() as f64;
        // Photo de nuit, pluie sur l'objectif, arbre devant : illisible.
        if plain.len() * 5 < (floor - roof) * w * 2 || even < 0.55 * plain.len() as f64 || color[0] < 50. {
            return None;
        }
        let shown = main(&plain);

        let holes = find(&dark, w, h);
        let up = |row: f64| (wall.high + ABOVE as i32) as f64 - row / PX as f64;
        let mut out = Vec::new();
        for c in &holes {
            let (x, y) = ([c.x as i64, (c.x + c.w) as i64], [c.y as i64, (c.y + c.h) as i64]);
            // Volets : deux bandes pareilles de chaque côté, distinctes du mur.
            let left = middle(&self.part([x[0] - 5, x[0] - 1], y));
            let right = middle(&self.part([x[1] + 1, x[1] + 5], y));
            let gap = |a: Lab, b: Lab| (0.5 * (a[0] - b[0])).hypot((a[1] - b[1]).hypot(a[2] - b[2]));
            let base = around((c.x + c.w / 2).min(w - 1), c.y + c.h / 2);
            let both = c.x >= 5 && c.x + c.w + 5 <= w;
            // Une ombre n'est pas un volet : il faut du clair, ou une vraie couleur.
            let panel = |c: Lab| gap(c, base) > 2.4 && (c[0] > base[0] - 14. || c[1].hypot(c[2]) > 7.);
            let pair = both && gap(left, right) < 3. && panel(left) && panel(right);
            out.push(Hole {
                x: x.map(|v| v as f64 / PX as f64),
                y: [up(y[1] as f64), up(y[0] as f64)],
                shutters: pair.then(|| middle(&[left, right, left, right])),
                score: c.score,
            });
        }
        // Rez-de-chaussée : passants, voitures et grilles trompent facilement, on y est plus exigeant.
        let ground = wall.low as f64;
        out.retain(|o| {
            // Sous la corniche, seule une vraie hauteur de fenêtre compte.
            let gap = wall.high as f64 - o.y[1];
            let clear = gap > 0.2 && (gap > 1.1 || o.y[1] - o.y[0] > 1.3);
            clear && (o.y[0] > ground + 2.6 || (o.y[0] > ground + 0.4 && o.score > 0.55))
        });
        // Croisillon ou appui pris pour une séparation : une seule fenêtre, coupée en deux.
        let mut k = 0;
        while k < out.len() {
            let (a, mid) = (out[k], (out[k].x[0] + out[k].x[1]) / 2.);
            let below =
                |b: &Hole| ((b.x[0] + b.x[1]) / 2. - mid).abs() < 0.6 && (-0.2..0.8).contains(&(a.y[0] - b.y[1]));
            if let Some(j) = out.iter().position(below) {
                let b = out[j];
                if a.y[1] - b.y[0] < 3.1 {
                    out[k].y[0] = b.y[0];
                    out[k].score = a.score.max(b.score);
                    out.remove(j);
                } else {
                    out.remove(if a.score < b.score { k } else { j });
                }
                k = 0;
            } else {
                k += 1;
            }
        }
        let even = even / plain.len() as f64;
        // De vraies fenêtres se répondent d'un étage ou d'une travée à l'autre ; des pierres ou des gouttes, non.
        let middle_of = |v: [f64; 2]| (v[0] + v[1]) / 2.;
        let mated = |a: &Hole| {
            let same = |b: &Hole| {
                let (dx, dy) = (middle_of(a.x) - middle_of(b.x), middle_of(a.y) - middle_of(b.y));
                (dx.abs() < 0.35) != (dy.abs() < 0.35) && dx.abs() + dy.abs() > 1.4
            };
            out.iter().any(same)
        };
        let paired = out.iter().filter(|h| mated(h)).count() as f64 / out.len().max(1) as f64;
        let clear = even > 0.68 && color[0] > 62.;
        let legible = clear && (out.is_empty() || paired >= 0.5);
        let sure = legible && color[1].hypot(color[2]) < 9. && color[2] > -1. && (out.len() >= 2 || color[0] > 74.);
        if std::env::var_os("TERRAGEN_FACADES").is_some() {
            println!(
                "LECTURE régulier {even:.2} appariées {paired:.2} clarté {:.0} trous {} : {legible} {sure}",
                color[0],
                out.len()
            );
        }
        Some(Reading {
            low: wall.low,
            color: shown,
            trust: 0.,
            sure,
            legible,
            holes: out,
            paint: self.paint(wall, color),
        })
    }

    /// Blocs du rez-de-chaussée franchement d'une autre couleur que le mur, par plages d'au moins trois de large.
    fn paint(&self, wall: &Wall, color: Lab) -> Vec<(usize, i32, Lab)> {
        let n = wall.length;
        let rows = ((wall.high - wall.low) / 2).clamp(0, 5) as usize;
        let cells: Vec<Option<Lab>> = (0..n * rows)
            .map(|k| {
                let (u, r) = ((k % n) as i64, (k / n) as i64);
                let (px, end) = (PX as i64, self.h as i64 - r * PX as i64);
                let mut all = self.part([u * px, (u + 1) * px], [end - px, end]);
                let dim = middle(&all)[0] < color[0] - 25.;
                // Le quart le plus coloré : lettres, reflets et vitrines délavent le reste.
                all.sort_by(|a, b| b[1].hypot(b[2]).total_cmp(&a[1].hypot(a[2])));
                all.truncate(all.len() / 4);
                let c = middle(&all);
                let leaf = c[1] < -2.5 && c[2] > 3.;
                let gap = (c[1] - color[1]).hypot(c[2] - color[2]);
                ((gap > 6. || dim && gap > 3.5) && !leaf).then_some(c)
            })
            .collect();
        let mut seen = vec![false; cells.len()];
        let mut out = Vec::new();
        for start in 0..cells.len() {
            let Some(first) = cells[start].filter(|_| !seen[start]) else { continue };
            seen[start] = true;
            let mut group = vec![start];
            let mut k = 0;
            while k < group.len() {
                let (u, r) = (group[k] % n, group[k] / n);
                let sides = [(u > 0, 0), (u + 1 < n, 1), (r > 0, 2), (r + 1 < rows, 3)];
                for (_, side) in sides.into_iter().filter(|s| s.0) {
                    let j = [group[k].wrapping_sub(1), group[k] + 1, group[k].wrapping_sub(n), group[k] + n][side];
                    let same = |c: Lab| (c[1] - first[1]).hypot(c[2] - first[2]) < 7.;
                    if !seen[j] && cells[j].is_some_and(same) {
                        seen[j] = true;
                        group.push(j);
                    }
                }
                k += 1;
            }
            let (left, right) = (group.iter().map(|i| i % n).min(), group.iter().map(|i| i % n).max());
            if right.unwrap() - left.unwrap() < 2 || group.len() < 4 {
                continue;
            }
            let shade = middle(&group.iter().filter_map(|&i| cells[i]).collect::<Vec<_>>());
            out.extend(group.iter().map(|&i| (i % n, wall.low + (i / n) as i32, shade)));
        }
        out
    }
}

#[derive(Clone, Copy)]
struct Spot {
    score: f64,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
}

/// Rectangles nettement plus sombres que leur pourtour ; ceux qui s'alignent avec d'autres sont favorisés.
fn find(dark: &[f64], w: usize, h: usize) -> Vec<Spot> {
    let mut sums = vec![0.; (w + 1) * (h + 1)];
    for y in 0..h {
        for x in 0..w {
            sums[(y + 1) * (w + 1) + x + 1] =
                dark[y * w + x] + sums[y * (w + 1) + x + 1] + sums[(y + 1) * (w + 1) + x] - sums[y * (w + 1) + x];
        }
    }
    let mean = |x: i64, y: i64, dx: i64, dy: i64| {
        let cut = |v: i64, max: usize| v.clamp(0, max as i64) as usize;
        let (a, b, c, d) = (cut(x, w), cut(x + dx, w), cut(y, h), cut(y + dy, h));
        let area = (b - a) * (d - c);
        if area == 0 {
            // Au bord du mur, on ne sait pas : à moitié pénalisé.
            return 0.5;
        }
        let at = |x: usize, y: usize| sums[y * (w + 1) + x];
        (at(b, d) - at(a, d) - at(b, c) + at(a, c)) / area as f64
    };
    let mut found = Vec::new();
    for dx in [5i64, 7, 9, 11, 14] {
        for dy in [8i64, 11, 14, 17, 20] {
            let ratio = dy as f64 / dx as f64;
            if !(1.05..=3.2).contains(&ratio) {
                continue;
            }
            for y in (ABOVE * PX) as i64..=h as i64 - dy {
                for x in 3..=w as i64 - dx - 3 {
                    let inside = mean(x, y, dx, dy);
                    if inside < 0.4 {
                        continue;
                    }
                    let (hx, hy) = (dx / 2, dy / 2);
                    let half = mean(x, y, dx, hy).min(mean(x, y + hy, dx, dy - hy)).min(mean(x, y, hx, dy)).min(mean(
                        x + hx,
                        y,
                        dx - hx,
                        dy,
                    ));
                    let (l, r) = (mean(x - 2, y, 2, dy), mean(x + dx, y, 2, dy));
                    let (t, b) = (mean(x, y - 2, dx, 2), mean(x, y + dy, dx, 2));
                    let ring = 0.45 * l.max(r) + 0.1 * (l + r) + 0.35 * t.max(0.6 * b);
                    let score = 0.6 * inside + 0.4 * half - ring + 0.004 * (dx + dy) as f64;
                    if score > 0.2 {
                        let (x, y, w, h) = (x as usize, y as usize, dx as usize, dy as usize);
                        found.push(Spot { score, x, y, w, h });
                    }
                }
            }
        }
    }
    found.sort_by(|a, b| b.score.total_cmp(&a.score).then((a.y, a.x).cmp(&(b.y, b.x))));
    let mut kept: Vec<Spot> = Vec::new();
    for c in found {
        let apart =
            |k: &Spot| c.y >= k.y + k.h + 2 || k.y >= c.y + c.h + 2 || c.x >= k.x + k.w + 2 || k.x >= c.x + c.w + 2;
        if kept.iter().all(apart) {
            kept.push(c);
        }
    }
    let close = |a: usize, b: usize, by: usize| a.abs_diff(b) <= by;
    let mates = |c: &Spot| {
        let like = |k: &&Spot| {
            let row = close(2 * k.y + k.h, 2 * c.y + c.h, 5);
            let column = close(2 * k.x + k.w, 2 * c.x + c.w, 5);
            (row != column) && k.score > 0.3 && close(k.h, c.h, 4) && close(k.w, c.w, 4)
        };
        kept.iter().filter(like).count().min(3)
    };
    let mut out: Vec<Spot> = kept
        .iter()
        .filter(|c| c.score + 0.08 * mates(c) as f64 > if mates(c) == 0 { 0.6 } else { 0.48 })
        .copied()
        .collect();
    out.sort_by_key(|c| (c.y, c.x));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_odd_photo_does_not_paint_the_wall() {
        let (stone, tarp, brick) = ([70., 0.5, 4.5], [65., 6.5, 1.], [60., 8.5, 7.]);
        let (color, trust) = agree(&[(tarp, true), (stone, false), (stone, true)]);
        assert!(trust > 0. && (color[1] - 0.5).abs() < 0.1, "{color:?} {trust}");
        assert_eq!(agree(&[(tarp, true)]).1, 0.);
        assert!(agree(&[(brick, true), (brick, true)]).1 > 1.5);
    }

    #[test]
    fn finds_the_windows_and_nothing_else() {
        let (w, h) = (12 * PX, 10 * PX);
        let mut dark = vec![0.; w * h];
        for (x0, y0) in [(10, 24), (44, 24), (70, 24), (10, 52), (44, 52)] {
            for y in y0..y0 + 14 {
                for x in x0..x0 + 8 {
                    // Croisillon blanc au milieu.
                    dark[y * w + x] = if x == x0 + 4 || y == y0 + 7 { 0.1 } else { 1. };
                }
            }
        }
        // Corniche : longue bande sombre, à ne pas prendre pour des fenêtres.
        (0..w).for_each(|x| (17..20).for_each(|y| dark[y * w + x] = 1.));
        let found = find(&dark, w, h);
        assert_eq!(found.len(), 5);
        assert!(found.iter().all(|f| [10, 44, 70].iter().any(|x| f.x.abs_diff(*x) <= 2)));
    }

    #[test]
    fn recovers_a_wrong_heading() {
        let side = 700;
        let flat = Relief { x0: -175., y0: -175., w: side, h: side, data: vec![0.; side * side], top: 0. };
        // Trois immeubles de hauteurs différentes autour de l'appareil.
        let mut data = vec![0f32; side * side];
        for (x0, y0, dx, dy, z) in [(20, 380, 300, 60, 18.), (400, 300, 80, 200, 9.), (300, 200, 90, 70, 26.)] {
            for y in y0..y0 + dy {
                (x0..x0 + dx).for_each(|x| data[y * side + x] = z);
            }
        }
        let town = Relief { x0: -175., y0: -175., w: side, h: side, data, top: 26. };
        let roof = |k: usize| {
            let (sin, cos) = ((k as f64 / 2. - 180. + 75.).to_radians()).sin_cos();
            let slope = (4..260)
                .filter_map(|s| Some((town.at(sin * s as f64 / 2., cos * s as f64 / 2.)? - EYE) / (s as f64 / 2.)));
            slope.fold(-0.1, f64::max).atan().to_degrees().clamp(-5., 80.)
        };
        let seen: Vec<f64> = (0..AROUND).map(roof).collect();
        let (at, yaw, error) = align(&seen, [2., -2.], 60., &Horizon::new(&town, &flat)).unwrap();
        assert!((yaw - 75.).abs() <= 1. && at[0].hypot(at[1]) < 0.1 && error < 0.5, "{at:?} {yaw} {error}");
    }

    /// Version d'origine, sans atlas ni ordre d'essai : la référence.
    fn align_simple(seen: &[f64], at: [f64; 2], heading: f64, surface: &Relief, soil: &Relief) -> Option<([f64; 2], f64, f64)> {
        let model = |p: [f64; 2]| -> Option<Vec<f64>> {
            let eye = soil.at(p[0], p[1])? + EYE;
            let toward = |k: usize| {
                let (sin, cos) = (k as f64 / AROUND as f64 * TAU).sin_cos();
                let above = surface.top - eye;
                let mut slope = -0.1f64;
                for s in 4..(REACH / STEP) as usize {
                    let r = s as f64 * STEP;
                    // Plus loin, même le point le plus haut du secteur ne dépasserait plus : inutile de continuer.
                    if above / if above > 0. { r } else { REACH } <= slope {
                        break;
                    }
                    if let Some(h) = surface.at(p[0] + sin * r, p[1] + cos * r) {
                        slope = slope.max((h - eye) / r);
                    }
                }
                slope.atan().to_degrees().clamp(-5., 80.)
            };
            Some((0..AROUND).map(toward).collect())
        };
        let mut best: Option<([f64; 2], f64, f64)> = None;
        for k in 0..25 {
            let shift = [(k % 5 - 2) as f64 * 2., (k / 5 - 2) as f64 * 2.];
            let p = [at[0] + shift[0], at[1] + shift[1]];
            let Some(roofs) = model(p) else { continue };
            for turn in -60..=60 {
                let start = ((heading + turn as f64) * 2.).round() as i64;
                let gap = |c: usize| {
                    let k = (c as i64 - AROUND as i64 / 2 + start).rem_euclid(AROUND as i64) as usize;
                    (roofs[k] - seen[c]).abs().min(12.)
                };
                let penalty = 0.05 * shift[0].hypot(shift[1]);
                let (mut sum, mut error) = (0., f64::MAX);
                for c in 0..AROUND {
                    sum += gap(c);
                    // Les écarts ne font que s'ajouter : on abandonne dès que ce cap ne peut plus gagner.
                    if c % 32 == 31 || c == AROUND - 1 {
                        error = sum / AROUND as f64 + penalty;
                        if best.is_some_and(|b| error >= b.2) {
                            break;
                        }
                    }
                }
                if best.is_none_or(|b| error < b.2) {
                    best = Some((p, start as f64 / 2., error));
                }
            }
        }
        best
    }

    /// Ville tirée au hasard : tours, cours sans donnée, sol en pente.
    fn city(seed: u64) -> (Relief, Relief) {
        let (w, h) = (640 + (seed as usize % 7), 620);
        let random = |k: u64| crate::ground::hash(k as i64, seed as i64, 5);
        let slope = 0.02 * random(1);
        let ground: Vec<f32> = (0..w * h).map(|k| (slope * (k % w) as f64) as f32).collect();
        let mut data = ground.clone();
        for b in 0..60 {
            let at = |k: u64, n: usize| (random(10 * b + k + 100) * n as f64) as usize;
            let (x0, y0, dx, dy) = (at(0, w - 90), at(1, h - 90), 8 + at(2, 80), 8 + at(3, 80));
            let z = if b % 9 == 0 { f32::NAN } else { (3. + 30. * random(10 * b + 104)) as f32 };
            (y0..y0 + dy).for_each(|y| (x0..x0 + dx).for_each(|x| data[y * w + x] = z));
        }
        let relief = |data: Vec<f32>| {
            let top = data.iter().fold(f32::MIN, |m, &v| m.max(v)) as f64;
            Relief { x0: -160.3, y0: -155.1, w, h, data, top }
        };
        (relief(data), relief(ground))
    }

    /// Même position, même cap et même écart que la version d'origine, au bit près, jusqu'aux bords du relief.
    #[test]
    fn recalage_identique_a_la_version_simple() {
        let mut found = 0;
        for seed in 0..24 {
            let (town, soil) = city(seed);
            let horizon = Horizon::new(&town, &soil);
            let random = |k: i64| crate::ground::hash(k, seed as i64, 9);
            let spread = if seed % 4 == 0 { 330. } else { 60. };
            let at = [spread * (random(1) - 0.5), spread * (random(2) - 0.5)];
            let seen: Vec<f64> = match seed % 3 {
                // Ciel uni : beaucoup d'égalités à départager.
                0 => vec![0.; AROUND],
                1 => (0..AROUND as i64).map(|k| 40. * random(k + 50)).collect(),
                _ => {
                    let mut roofs = horizon.roofs([at[0] / 3., at[1] / 3.]).unwrap_or(vec![0.; AROUND]);
                    roofs.rotate_left((random(3) * 700.) as usize);
                    roofs
                }
            };
            let heading = 360. * random(4);
            let (fast, simple) =
                (align(&seen, at, heading, &horizon), align_simple(&seen, at, heading, &town, &soil));
            assert_eq!(fast.map(|f| (f.0, f.1, f.2.to_bits())), simple.map(|f| (f.0, f.1, f.2.to_bits())), "{seed}");
            found += fast.is_some() as usize;
        }
        assert!(found > 15);
    }

    #[test]
    fn medianes_identiques_au_tri() {
        let random = |k: usize| (crate::ground::hash(k as i64, 3, 8) * 20.).floor();
        for n in 1..60 {
            let all: Vec<Lab> = (0..n).map(|k| [random(k), random(k + 1000), random(k + 2000)]).collect();
            for skip in [35, 95] {
                let mut sorted = all.clone();
                sorted.sort_by(|a, b| a[0].total_cmp(&b[0]));
                let tail = &sorted[n * skip / 100..];
                let expected: Lab = std::array::from_fn(|k| {
                    let mut v: Vec<f64> = tail.iter().map(|c| c[k]).collect();
                    v.sort_by(f64::total_cmp);
                    v[v.len() / 2]
                });
                let mut v: Vec<(Lab, usize)> = all.iter().copied().zip(0..).collect();
                assert_eq!(middle_of_light(&mut v, skip), expected);
            }
        }
        assert_eq!(median(vec![]), 0.);
    }
}
