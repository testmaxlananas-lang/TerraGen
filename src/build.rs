//! Construction de la zone : terrain LiDAR et murs en laine, un bâtiment par couleur.

use crate::Result;
use crate::ground::{self, Site};
use crate::house::{self, Plot, Town};
use crate::ign::{self, Bounds, Footprint};
use crate::job::{self, CancelOnDrop, Outcome, Token};
use crate::palette::{self, Catalog};
use crate::photo::{self, Album, Early, Stats};
use crate::progress::{self, PHOTOS, Report, Waiting};
use crate::projection::{from_geo, to_geo};
/// Parallélisation des boucles indépendantes (projection, échantillonnage LiDAR).
use crate::par;
use crate::trees::{self, Decor};
use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};

/// Le format `.schem` écrit largeur et longueur sur 16 bits.
const FORMAT_SIDE: i32 = u16::MAX as i32;
/// Au-delà, les tableaux de la zone dépasseraient la mémoire d'un ordinateur courant de très loin.
const MAX_COLUMNS: u64 = 1 << 28;
const NONE: u32 = u32::MAX;

#[derive(Clone, Copy)]
pub struct Wall {
    pub color: u8,
    pub top: i32,
}

#[derive(Clone, Copy)]
pub struct Column {
    pub ground: i32,
    /// Bloc de surface, indice dans `Scene::surfaces`.
    pub surface: u16,
    /// Dernier bloc d'eau ; `ground` est alors le fond.
    pub water: Option<i32>,
    pub wall: Option<Wall>,
    /// Sol de la plus basse voisine : le flanc se voit au-dessus.
    pub low: i32,
    /// Mur de soutènement, à maçonner.
    pub retaining: bool,
    pub rail: bool,
    /// Dalle posée sur le sol, indice dans `Scene::surfaces`.
    pub slab: Option<u16>,
}

pub struct Building {
    pub center: [f64; 2],
    pub ground: f64,
    pub gutter: f64,
    /// Gouttière selon la BD TOPO, pour contrôle.
    pub reference: Option<f64>,
    pub color: u8,
}

impl Building {
    /// LiDAR et BD TOPO en désaccord sur la hauteur.
    pub fn doubtful(&self) -> bool {
        self.reference.is_some_and(|r| (r - self.gutter).abs() > 3.)
    }
}

/// Colonnes de blocs ; `None` = hors sélection, à ne pas toucher au collage.
pub struct Scene {
    pub x0: i32,
    pub z0: i32,
    pub width: usize,
    pub length: usize,
    pub columns: Vec<Option<Column>>,
    pub buildings: Vec<Building>,
    pub ignored: usize,
    /// Blocs de sol utilisés, avec leur couleur perçue.
    pub surfaces: Vec<(String, palette::Lab)>,
    /// Pierres des murs de soutènement, indices dans `surfaces`.
    /// Dégradé des murs, du plus sombre au plus clair.
    pub masonry: Vec<u16>,
    pub houses: Decor,
    pub trees: Decor,
    pub warnings: Vec<String>,
    /// Ce que sont devenues les photos de rue.
    pub photos: Option<Stats>,
}

pub type Rings = Vec<Vec<[f64; 2]>>;

struct Shape {
    rings: Rings,
    cells: Vec<[i32; 2]>,
}

fn project(rings: &Rings) -> Result<Rings> {
    rings
        .iter()
        .map(|r| {
            r.iter().map(|p| from_geo(p[0], p[1]).ok_or_else(|| "point hors de France métropolitaine".into())).collect()
        })
        .collect()
}

/// Cellules dont le centre est dans le polygone (règle pair-impair, donc les cours sont exclues).
pub fn fill(rings: &Rings) -> Vec<[i32; 2]> {
    let zs = || rings.iter().flatten().map(|p| p[1]);
    let (lo, hi) = (zs().fold(f64::MAX, f64::min), zs().fold(f64::MIN, f64::max));
    let mut cells = Vec::new();
    for z in lo.floor() as i32..=hi.floor() as i32 {
        let cz = z as f64 + 0.5;
        let mut cuts: Vec<f64> = Vec::new();
        for r in rings {
            for i in 0..r.len() {
                let (a, b) = (r[i], r[(i + 1) % r.len()]);
                if (a[1] <= cz) != (b[1] <= cz) {
                    cuts.push(a[0] + (cz - a[1]) / (b[1] - a[1]) * (b[0] - a[0]));
                }
            }
        }
        cuts.sort_by(f64::total_cmp);
        for pair in cuts.chunks_exact(2) {
            for x in (pair[0] - 0.5).ceil() as i32..=(pair[1] - 0.5).floor() as i32 {
                cells.push([x, z]);
            }
        }
    }
    cells
}

/// Même tracé que `//line` de WorldEdit entre deux blocs.
fn line(a: [f64; 2], b: [f64; 2]) -> impl Iterator<Item = [i32; 2]> {
    let (a, b) = (a.map(f64::floor), b.map(f64::floor));
    let (dx, dz) = (b[0] - a[0], b[1] - a[1]);
    let steps = dx.abs().max(dz.abs()).max(1.);
    (0..=steps as i32).map(move |i| {
        let t = i as f64 / steps;
        [(a[0] + t * dx).round() as i32, (a[1] + t * dz).round() as i32]
    })
}

fn median(mut v: Vec<f64>) -> Option<f64> {
    v.sort_by(f64::total_cmp);
    v.get(v.len() / 2).copied()
}

fn check_size(w: i64, l: i64) -> Result<()> {
    if w.max(l) > FORMAT_SIDE as i64 || (w as u64).saturating_mul(l as u64) > MAX_COLUMNS {
        return Err(format!("zone de {w} × {l} blocs : trop grande pour un seul .schem").into());
    }
    Ok(())
}

struct Grid {
    x0: i32,
    z0: i32,
    w: i32,
    l: i32,
}

/// Colonnes d'un seul tenant, par les côtés.
fn groups(grid: &Grid, cells: &std::collections::HashSet<usize>) -> Vec<Vec<usize>> {
    let mut left = cells.clone();
    let mut order: Vec<usize> = cells.iter().copied().collect();
    order.sort_unstable();
    let mut out = Vec::new();
    for start in order {
        if !left.remove(&start) {
            continue;
        }
        let mut group = vec![start];
        let mut k = 0;
        while k < group.len() {
            let (x, z) = ((group[k] as i32 % grid.w) + grid.x0, (group[k] as i32 / grid.w) + grid.z0);
            group.extend(sides([x, z]).iter().filter_map(|c| grid.index(*c)).filter(|i| left.remove(i)));
            k += 1;
        }
        out.push(group);
    }
    out
}

impl Grid {
    fn index(&self, [x, z]: [i32; 2]) -> Option<usize> {
        let (x, z) = (x - self.x0, z - self.z0);
        (x >= 0 && z >= 0 && x < self.w && z < self.l).then(|| (z * self.w + x) as usize)
    }
}

pub fn around(c: [i32; 2], r: i32) -> impl Iterator<Item = [i32; 2]> {
    (-r..=r).flat_map(move |dz| (-r..=r).map(move |dx| [c[0] + dx, c[1] + dz]))
}

fn sides([x, z]: [i32; 2]) -> [[i32; 2]; 4] {
    [[x + 1, z], [x - 1, z], [x, z + 1], [x, z - 1]]
}

/// `zone` : sommets de la sélection en longitude / latitude.
/// `catalog` : blocs utilisables au sol ; sans lui, le terrain reste en herbe.
pub fn build(zone: &[[f64; 2]], y_offset: i32, catalog: Option<&Catalog>, report: Report) -> Result<Scene> {
    if zone.len() < 3 || zone.iter().flatten().any(|v| !v.is_finite()) {
        return Err("il faut au moins 3 points".into());
    }
    let selection = project(&vec![zone.to_vec()])?;
    let range = |points: &[[f64; 2]], k: usize| {
        points.iter().fold((f64::MAX, f64::MIN), |(lo, hi), p| (lo.min(p[k]), hi.max(p[k])))
    };
    let (sx, sz) = (range(&selection[0], 0), range(&selection[0], 1));
    // Vérifié avant tout téléchargement.
    check_size((sx.1 - sx.0).ceil() as i64, (sz.1 - sz.0).ceil() as i64)?;

    let (lon, lat) = (range(zone, 0), range(zone, 1));
    let wfs = Bounds { lon0: lon.0, lat0: lat.0, lon1: lon.1, lat1: lat.1 };
    let wait = Waiting::new(report, "Téléchargement des bâtiments", &["cadastre", "BD TOPO", "monuments"]);
    let (cadastre, bdtopo, places) = std::thread::scope(|s| {
        let layer = "CADASTRALPARCELS.PARCELLAIRE_EXPRESS:batiment";
        let a = par::spawn(s, || wait.track("cadastre", || ign::buildings(layer, wfs)));
        let b = par::spawn(s, || wait.track("BD TOPO", || ign::buildings("BDTOPO_V3:batiment", wfs)));
        let places = "BDTOPO_V3:zone_d_activite_ou_d_interet";
        let c = par::spawn(s, || wait.track("monuments", || ign::buildings(places, wfs)));
        (par::join(a), par::join(b), par::join(c))
    });
    let (cadastre, bdtopo) = (cadastre?, bdtopo?);
    // Un bâtiment qui déborde de la projection n'empêche pas de construire les autres.
    let shape = |f: &Footprint| {
        let rings = project(&f.rings).ok()?;
        Some(Shape { cells: fill(&rings), rings })
    };
    let parcels: Vec<Option<Shape>> = par::map(cadastre.len(), &|k| shape(&cadastre[k]));
    let topo: Vec<Option<Shape>> = par::map(bdtopo.len(), &|k| shape(&bdtopo[k]));

    // La fiche d'un opéra ou d'un hôtel de ville dit seulement « commercial » ; c'est cette couche qui le nomme.
    let named = places.is_ok();
    let mut landmark: std::collections::HashSet<[i32; 2]> = std::collections::HashSet::new();
    for f in places.unwrap_or_default().iter().filter(|f| house::is_landmark(f.props["nature"].as_str().unwrap_or("")))
    {
        landmark.extend(shape(f).into_iter().flat_map(|s| s.cells));
    }

    // Un bâtiment est retenu s'il est majoritairement dans la sélection.
    let inside: std::collections::HashSet<[i32; 2]> = fill(&selection).into_iter().collect();
    let mostly = |s: &Shape| s.cells.iter().filter(|c| inside.contains(*c)).count() * 2 > s.cells.len();
    let taken: std::collections::HashSet<[i32; 2]> =
        parcels.iter().flatten().flat_map(|s| s.cells.iter().copied()).collect();
    // Bâtiments récents ou publics que le cadastre ne connaît pas encore : la BD TOPO les donne.
    let missing = bdtopo.iter().zip(&topo).filter_map(|(f, s)| {
        let s = s.as_ref()?;
        let real = f.props["etat_de_l_objet"].as_str().is_none_or(|e| e == "En service")
            && f.props["construction_legere"].as_bool() != Some(true);
        let new = s.cells.iter().filter(|c| taken.contains(*c)).count() * 10 < s.cells.len();
        (real && new).then_some(s)
    });
    let (shapes, cut): (Vec<&Shape>, Vec<&Shape>) =
        parcels.iter().flatten().chain(missing).filter(|s| !s.cells.is_empty()).partition(|s| mostly(s));
    let cut = cut.iter().filter(|s| s.cells.iter().filter(|c| inside.contains(*c)).count() > 20).count();

    let all: Vec<[f64; 2]> =
        selection[0].iter().chain(shapes.iter().flat_map(|s| s.rings.iter().flatten())).copied().collect();
    let (gx, gz) = (range(&all, 0), range(&all, 1));
    let (x0, z0) = (gx.0.floor() as i32 - 2, gz.0.floor() as i32 - 2);
    let grid = Grid { x0, z0, w: gx.1.floor() as i32 + 3 - x0, l: gz.1.floor() as i32 + 3 - z0 };
    check_size(grid.w as i64, grid.l as i64)?;
    let size = grid.w as usize * grid.l as usize;

    // Projection de la grille de blocs : chaque colonne est indépendante.
    let projected: Vec<Option<[f64; 2]>> = par::map(size, &|i| {
        let x = (i % grid.w as usize) as i32;
        let z = (i / grid.w as usize) as i32;
        to_geo((x0 + x) as f64 + 0.5, (z0 + z) as f64 + 0.5)
    });
    let geo: Vec<[f64; 2]> = projected
        .into_iter()
        .map(|p| p.ok_or("point hors de France métropolitaine"))
        .collect::<std::result::Result<_, _>>()?;
    let (lon, lat) = (range(&geo, 0), range(&geo, 1));
    const MARGIN: f64 = 3e-5;
    let bounds = Bounds { lon0: lon.0 - MARGIN, lat0: lat.0 - MARGIN, lon1: lon.1 + MARGIN, lat1: lat.1 + MARGIN };
    // Le serveur des photos est le plus lent : la recherche part dès que l'emprise est connue.
    let early = catalog.map(|_| Early::start(bounds));
    // Les photos de rue se recalent sur les toits alentour : autant tout demander en une fois.
    let margin = if catalog.is_some() && !shapes.is_empty() { photo::AROUND_ZONE + 5. } else { 0. };
    let wait = Waiting::new(report, "Téléchargement du relief LiDAR", &["sol", "toits et arbres"]);
    let (mnt, mns) = std::thread::scope(|s| {
        let a = par::spawn(s, || wait.track("sol", || ign::lidar("MNT", bounds, margin)));
        let b = par::spawn(s, || wait.track("toits et arbres", || ign::lidar("MNS", bounds, margin)));
        (par::join(a), par::join(b))
    });
    let (mnt, mns) = (mnt?, mns?);
    let sample = |r: &ign::Raster| -> Vec<Option<f64>> { par::map(size, &|i| r.sample(geo[i][0], geo[i][1])) };
    let mut ground = sample(&mnt);
    let mut surface = sample(&mns);
    // Le LiDAR HD ne couvre pas encore toute la France : les relevés précédents bouchent ses trous.
    let holes = ground.iter().filter(|h| h.is_none()).count();
    let mut older = None;
    if holes > 0 {
        let wait = Waiting::new(report, "Relief sans LiDAR HD", &["sol", "toits et arbres"]);
        let (soil, tops) = std::thread::scope(|s| {
            let a = par::spawn(s, || wait.track("sol", || ign::older("MNT", bounds)));
            let b = par::spawn(s, || wait.track("toits et arbres", || ign::older("MNS", bounds)));
            (par::join(a), par::join(b))
        });
        let soil = soil?;
        ground.iter_mut().zip(sample(&soil)).for_each(|(h, old)| *h = h.or(old));
        // Sans ces toits-là, la BD TOPO donne encore la hauteur des bâtiments.
        if let Ok(tops) = tops {
            surface.iter_mut().zip(sample(&tops)).for_each(|(h, old)| *h = h.or(old));
        }
        older = Some(soil);
    }
    // Au large, aucun relevé : la mer, si le reste de la zone y descend.
    let known = ground::quantile(&mut ground.iter().flatten().copied().collect::<Vec<_>>(), 0.02);
    let offshore = ground.iter().filter(|h| h.is_none()).count();
    if offshore == size || (offshore > 0 && known > 6.) {
        return Err("pas de relief connu sur toute la zone".into());
    }
    let ground: Vec<f64> = ground.into_iter().map(|h| h.unwrap_or(known.clamp(-4., 0.5))).collect();
    // Dénivelé d'un bord à l'autre de chaque bloc.
    let slope: Vec<f64> = par::map(size, &|i| {
        let p = [(i as i32 % grid.w + x0) as f64 + 0.5, (i as i32 / grid.w + z0) as f64 + 0.5];
        let read = |g: [f64; 2]| mnt.sample(g[0], g[1]).or_else(|| older.as_ref()?.sample(g[0], g[1]));
        let at = |dx: f64, dz: f64| to_geo(p[0] + dx, p[1] + dz).and_then(read);
        let gap = |a: Option<f64>, b: Option<f64>| a.zip(b).map_or(0., |(a, b)| a - b);
        gap(at(0.5, 0.), at(-0.5, 0.)).hypot(gap(at(0., 0.5), at(0., -0.5)))
    });

    // Altitudes de gouttière de la BD TOPO, posées sur la grille.
    let mut reference = vec![f64::NAN; size];
    for (f, s) in bdtopo.iter().zip(&topo) {
        if let (Some(alt), Some(s)) = (f.props["altitude_minimale_toit"].as_f64(), s) {
            for i in s.cells.iter().filter_map(|c| grid.index(*c)) {
                reference[i] = alt;
            }
        }
    }

    // Hauteurs, puis tracé du plus haut au plus bas : un mur mitoyen revient au plus haut.
    let mut ignored = 0;
    let mut plans: Vec<(Building, Vec<[i32; 2]>, Vec<usize>, usize)> = Vec::new();
    for (k, s) in shapes.iter().enumerate() {
        job::check();
        report("Hauteur des bâtiments", &format!("{} sur {}", k + 1, shapes.len()));
        let mut wall: Vec<[i32; 2]> = Vec::new();
        for r in &s.rings {
            for i in 0..r.len() {
                wall.extend(line(r[i], r[(i + 1) % r.len()]));
            }
        }
        wall.sort();
        wall.dedup();
        let is_wall: std::collections::HashSet<_> = wall.iter().copied().collect();
        let mut cells: Vec<usize> = s.cells.iter().filter_map(|c| grid.index(*c)).collect();
        // Bande de toit juste derrière les murs.
        let band: Vec<f64> = s
            .cells
            .iter()
            .filter(|c| !is_wall.contains(*c) && around(**c, 2).any(|n| is_wall.contains(&n)))
            .filter_map(|c| surface[grid.index(*c)?])
            .collect();
        let base = median(cells.iter().map(|&i| ground[i]).collect()).unwrap();
        let known = median(cells.iter().map(|&i| reference[i]).filter(|v| !v.is_nan()).collect());
        let gutter = median(band).or(known).unwrap_or(base);
        if gutter - base < 1.5 {
            ignored += 1;
            continue;
        }
        // Le cadastre dessine souvent l'îlot plein : là où le LiDAR voit le sol, c'est une cour.
        if gutter - base >= 5. {
            let open: std::collections::HashSet<usize> =
                cells.iter().copied().filter(|&i| surface[i].is_some_and(|h| h - ground[i] < 2.)).collect();
            let courts = groups(&grid, &open);
            let yard: std::collections::HashSet<usize> =
                courts.into_iter().filter(|g| g.len() >= 9).flatten().collect();
            // Jamais au point de vider le bâtiment : le LiDAR peut dater d'avant sa construction.
            if 2 * yard.len() < cells.len() {
                cells.retain(|i| !yard.contains(i));
                wall.retain(|c| grid.index(*c).is_none_or(|i| !yard.contains(&i)));
            }
        }
        let n = s.cells.len() as f64;
        let mid = |k: usize| s.cells.iter().map(|c| c[k] as f64 + 0.5).sum::<f64>() / n;
        let center = to_geo(mid(0), mid(1)).ok_or("projection impossible")?;
        plans.push((Building { center, ground: base, gutter, reference: known, color: 0 }, wall, cells, k));
    }
    plans.sort_by(|a, b| b.0.gutter.total_cmp(&a.0.gutter));

    report("Tracé des murs", "");
    let mut owner = vec![NONE; size];
    let mut footprint = vec![NONE; size];
    let mut colors: Vec<u8> = Vec::new();
    for (id, (_, wall, cells, _)) in plans.iter().enumerate() {
        let id = id as u32;
        for &i in cells {
            footprint[i] = id;
        }
        let mut mine: Vec<[i32; 2]> = Vec::new();
        for &c in wall {
            let i = grid.index(c).unwrap();
            if owner[i] == NONE {
                owner[i] = id;
                mine.push(c);
            }
        }
        // Un bloc collé au mur du voisin et sans face extérieure double le mitoyen : on l'enlève.
        for &c in &mine {
            let near: Vec<usize> = sides(c).iter().filter_map(|n| grid.index(*n)).collect();
            let doubled = near.iter().any(|&n| owner[n] != NONE && owner[n] != id);
            let open = near.iter().any(|&n| owner[n] == NONE && footprint[n] != id);
            if doubled && !open {
                let i = grid.index(c).unwrap();
                owner[i] = NONE;
                footprint[i] = id;
            }
        }
        let mut used = [false; 16];
        for n in wall.iter().flat_map(|c| around(*c, 2)).filter_map(|n| grid.index(n)) {
            if owner[n] < id {
                used[colors[owner[n] as usize] as usize] = true;
            }
        }
        let free: Vec<u8> = (0..16).filter(|&k| !used[k as usize]).collect();
        colors.push(if free.is_empty() { id as u8 % 16 } else { free[id as usize % free.len()] });
    }

    let built: Vec<bool> = (0..size).map(|i| footprint[i] != NONE || owner[i] != NONE).collect();
    let own: Vec<u32> = (0..size).map(|i| if owner[i] != NONE { owner[i] } else { footprint[i] }).collect();
    // Une photo sert si un bâtiment est à portée de lecture.
    let useful = |p: [f64; 2]| {
        let Some([x, z]) = from_geo(p[0], p[1]) else { return false };
        around([x.floor() as i32, z.floor() as i32], 22).filter_map(|c| grid.index(c)).any(|i| own[i] != NONE)
    };
    // Les photos ne dépendent pas du sol, et leur serveur est le plus lent : les deux avancent ensemble.
    let (mut paint, album) = std::thread::scope(|s| -> Result<_> {
        let (Some(catalog), Some(early)) = (catalog, early) else {
            let blocks = vec!["minecraft:grass_block[snowy=false]".to_string()];
            let colors = vec![[50., 0., 0.]];
            return Ok((ground::Paint { cells: vec![0; size], blocks, colors, ..Default::default() }, None));
        };
        // Si le sol échoue, les photos s'arrêtent aussi.
        let photos = CancelOnDrop(Token::child());
        let token = photos.0.clone();
        // Sans bâtiment, elles ne serviraient à rien : la recherche déjà partie s'arrête là.
        let relief = [&mns, &mnt];
        let open = move || job::run(token, || Album::open(early, relief, &useful, &tally(report)));
        let album = built.contains(&true).then(|| s.spawn(open));
        let width = grid.w as usize;
        let site =
            Site { x0, z0, width, bounds, geo: &geo, ground: &ground, slope: &slope, surface: &surface, built: &built };
        let mut paint = crate::trace::time("sol : total", || ground::paint(&site, catalog, report))?;
        if offshore > 0 {
            let part = (100 * offshore).div_ceil(size);
            paint.warnings.push(format!("Aucun relief connu sur {part} % de la zone : prise pour la mer."));
        }
        if holes > offshore {
            let part = (100 * (holes - offshore)).div_ceil(size);
            paint.warnings.push(format!(
                "Pas encore de LiDAR HD sur {part} % de la zone : relief pris dans des relevés plus anciens, moins précis."
            ));
        }
        if cut > 0 {
            paint.warnings.push(format!(
                "Bâtiments laissés de côté, car surtout hors de la zone : {cut}. Agrandissez-la pour les avoir."
            ));
        }
        // Sans photos, on construit quand même ; mais on le dit.
        let album = match album.map(par::join) {
            Some(Outcome::Completed(album)) => album,
            None | Some(Outcome::Cancelled) => None,
            Some(Outcome::Failed(e)) => {
                paint.warnings.push(format!("photos de rue indisponibles ({e}) : façades sans fenêtres"));
                None
            }
        };
        job::check();
        report(PHOTOS, "");
        Ok((paint, album))
    })?;

    let kept: Vec<usize> = plans.iter().flat_map(|p| p.2.iter().copied()).collect();
    let mut active = vec![false; size];
    inside.iter().filter_map(|c| grid.index(*c)).chain(kept).for_each(|i| active[i] = true);
    let columns: Vec<Option<Column>> = (0..size)
        .map(|i| {
            let wall = (owner[i] != NONE && catalog.is_none()).then(|| Wall {
                color: colors[owner[i] as usize],
                top: plans[owner[i] as usize].0.gutter.floor() as i32 + y_offset,
            });
            let pool = paint.water.cells.get(i).copied().flatten();
            // Ni mur, ni eau : la place d'une rambarde ou d'une dalle.
            let free = wall.is_none() && pool.is_none();
            let floor = paint.level.get(i).copied().unwrap_or(ground[i].floor() as i32);
            (active[i] || owner[i] != NONE).then(|| Column {
                ground: floor + y_offset,
                water: pool.filter(|p| p.bed < p.level).map(|p| p.level + y_offset),
                surface: paint.cells[i],
                low: paint.low.get(i).copied().unwrap_or(floor) + y_offset,
                retaining: paint.wall.get(i).copied().unwrap_or(false),
                rail: paint.rail.get(i).copied().unwrap_or(false) && free,
                slab: paint.slab.get(i).copied().flatten().filter(|_| free),
                wall,
            })
        })
        .collect();

    let mut photos = None;
    // Fiche BD TOPO de chaque bâtiment : celle qui recouvre le plus de ses blocs.
    let (houses, tops) = if let Some(catalog) = catalog {
        let mut votes: Vec<std::collections::HashMap<usize, usize>> = vec![Default::default(); plans.len()];
        for (k, s) in topo.iter().enumerate() {
            for i in s.iter().flat_map(|s| &s.cells).filter_map(|c| grid.index(*c)).filter(|&i| own[i] != NONE) {
                *votes[own[i] as usize].entry(k).or_default() += 1;
            }
        }
        let card = |v: &std::collections::HashMap<usize, usize>| {
            v.iter().max_by_key(|(k, n)| (**n, **k)).map(|(&k, _)| &bdtopo[k].props)
        };
        if !named {
            paint.warnings.push(
                "Lieux nommés de l'IGN indisponibles : un monument peut recevoir des fenêtres d'immeuble.".into(),
            );
        }
        // Un petit local dans le périmètre d'un musée reste un immeuble ordinaire.
        let famous = |k: usize| {
            let cells = &shapes[k].cells;
            cells.len() >= 400 && 10 * cells.iter().filter(|c| landmark.contains(*c)).count() > 6 * cells.len()
        };
        let plots: Vec<Plot> = plans
            .iter()
            .zip(&votes)
            .map(|(p, v)| Plot { rings: &shapes[p.3].rings, gutter: p.0.gutter, props: card(v), landmark: famous(p.3) })
            .collect();
        let photo = paint.photo.take().ok_or("photo aérienne absente")?;
        let color = |i: usize| photo.sample(geo[i][0], geo[i][1]).map(palette::from_srgb);
        let town = Town {
            album: album.as_ref(),
            x0,
            z0,
            width: grid.w as usize,
            y_offset,
            columns: &columns,
            surface: &surface,
            own: &own,
            street: &paint.street,
            photo: &color,
            catalog,
        };
        let built =
            town.raise(&plots, &|k| report("Bâtiments", &format!("murs, fenêtres et toit, {} sur {}", k + 1, plots.len())));
        if let Some(album) = &album {
            let stats = album.stats();
            if album.lost() > 0 {
                paint.warnings.push(format!(
                    "{} photos de rue sur {} n'ont pas pu être téléchargées : régénérer la zone les redemandera.",
                    album.lost(),
                    stats.eligible
                ));
            }
            photos = Some(stats);
        }
        built
    } else {
        (Decor::default(), vec![None; size])
    };

    let roof = |i: usize| {
        if tops[i].is_some() {
            return tops[i];
        }
        let id = [owner[i], footprint[i]].into_iter().find(|&id| id != NONE)?;
        Some(plans[id as usize].0.gutter.floor() as i32 + y_offset)
    };
    let trees = match catalog.and_then(|c| c.trees.as_ref()) {
        Some(library) => trees::stamp(library, &paint.trees, &columns, grid.w as usize, &roof, &|i| paint.soft[i]),
        None => Decor::default(),
    };

    let buildings = plans.into_iter().zip(&colors).map(|((b, ..), &color)| Building { color, ..b }).collect();
    Ok(Scene {
        x0,
        z0,
        width: grid.w as usize,
        length: grid.l as usize,
        columns,
        buildings,
        ignored,
        houses,
        trees,
        masonry: paint.masonry,
        surfaces: paint.blocks.into_iter().zip(paint.colors).collect(),
        warnings: paint.warnings,
        photos,
    })
}

/// Avancement des photos : débit, pertes et temps restant au rythme constaté.
fn tally(report: Report) -> impl Fn(usize, usize, usize, usize) + Sync {
    let start = std::time::Instant::now();
    // Le serveur principal accepte une rafale puis ralentit : seul le rythme récent annonce la suite.
    let recent = Mutex::new(VecDeque::from([(0., 0)]));
    move |done, total, kept, lost| {
        let spent = start.elapsed().as_secs_f64();
        let rate = {
            let mut recent = recent.lock().unwrap_or_else(PoisonError::into_inner);
            recent.push_back((spent, done));
            while recent.len() > 2 && recent[1].0 < spent - 15. {
                recent.pop_front();
            }
            done.saturating_sub(recent[0].1) as f64 / (spent - recent[0].0).max(0.1)
        };
        let mut text = format!("{done} sur {total}, dont {kept} recalées sur la ligne de toits du LiDAR");
        if lost > 0 {
            text += &format!(", {lost} non téléchargées");
        }
        // Les premières ne disent encore rien du rythme.
        if spent > 3. && done < total && rate > 0. {
            text += &format!("\n{rate:.1} par seconde, encore {}", progress::duration((total - done) as f64 / rate));
        }
        report(PHOTOS, &text);
    }
}

impl Scene {
    /// Y minimum et maximum du schematic (inclus).
    pub fn y_range(&self) -> (i32, i32) {
        let cols = || self.columns.iter().flatten();
        let low = cols().map(|c| c.ground.min(c.low)).min().unwrap_or(0) - 5;
        // Marge d'air au-dessus du sol, pour effacer un ancien terrain plus haut.
        let high = cols().map(|c| c.wall.map_or(c.ground, |w| w.top).max(c.water.unwrap_or(c.ground) + 12)).max();
        let last = |d: &Decor| d.blocks.last().map_or(i32::MIN, |b| b.0);
        let top = last(&self.trees).max(last(&self.houses));
        (low, high.unwrap_or(low).max(top))
    }
}
