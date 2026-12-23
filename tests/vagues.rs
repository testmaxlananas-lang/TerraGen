//! Vagues d'essais : des zones tirées au hasard en France, construites pour de vrai, puis passées au crible.
//! La graine fixe les zones : une vague se rejoue à l'identique.
//!
//! `TERRAGEN_VAGUE=<première>-<dernière> cargo test --release --test vagues -- --ignored --nocapture`

use mc_exporter::registry::Registry;
use mc_exporter::schem::parse_state_string;
use std::fmt::Write as _;
use std::io::{Read, Write as _};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;
use terragen::build::{self, Scene};
use terragen::ground::hash;
use terragen::job::{self, Outcome, Token};
use terragen::palette::{self, Catalog};
use terragen::{gzip, minecraft, schem};

/// Contour grossier de la métropole : la mer, les pays voisins et les îles y débordent, exprès.
const FRANCE: [[f64; 2]; 36] = [
    [2.5, 51.05], [4.2, 49.95], [6.3, 49.45], [8.1, 48.95], [7.55, 47.6], [6.9, 47.2], [6.1, 46.3], [6.8, 46.4],
    [7.0, 45.9], [6.7, 45.1], [7.0, 44.7], [6.95, 44.3], [7.6, 43.85], [6.6, 43.15], [5.0, 43.35], [3.9, 43.5],
    [3.05, 43.0], [3.1, 42.45], [1.5, 42.5], [-0.3, 42.75], [-1.7, 43.35], [-1.25, 44.6], [-1.1, 45.6],
    [-1.9, 46.6], [-2.6, 47.4], [-4.4, 47.9], [-4.7, 48.4], [-3.5, 48.75], [-2.0, 48.65], [-1.6, 48.7],
    [-1.85, 49.65], [-1.2, 49.4], [0.1, 49.45], [0.3, 49.75], [1.5, 50.15], [1.6, 50.85],
];

/// Lieux qui concentrent les difficultés ; la zone est tirée à moins de 300 m.
const PLACES: [(&str, f64, f64); 48] = [
    ("Paris 11e", 48.8590, 2.3800), ("Lyon Croix-Rousse", 45.7745, 4.8320), ("Marseille port", 43.2951, 5.3700),
    ("Nice", 43.6960, 7.2710), ("Bordeaux quais", 44.8410, -0.5690), ("Strasbourg cathédrale", 48.5818, 7.7510),
    ("Lille", 50.6370, 3.0630), ("Nantes", 47.2130, -1.5560), ("Toulouse Garonne", 43.6000, 1.4390),
    ("Rouen", 49.4400, 1.0940), ("Colmar", 48.0740, 7.3580), ("Annecy canal", 45.8990, 6.1270),
    ("Chamonix", 45.9230, 6.8690), ("Carcassonne", 43.2060, 2.3640), ("Mont-Saint-Michel", 48.6360, -1.5110),
    ("Étretat", 49.7070, 0.2030), ("Saint-Malo", 48.6490, -2.0260), ("Rocamadour", 44.7990, 1.6170),
    ("Bonifacio", 41.3870, 9.1590), ("Ajaccio", 41.9190, 8.7380), ("Calais port", 50.9670, 1.8520),
    ("Gavarnie", 42.7340, -0.0110), ("Menton frontière", 43.7850, 7.5280), ("Pont de Kehl", 48.5740, 7.8000),
    ("Saint-Tropez", 43.2720, 6.6400), ("La Rochelle", 46.1570, -1.1530), ("Dune du Pilat", 44.5890, -1.2130),
    ("Val Thorens", 45.2980, 6.5800), ("Verdon", 43.7830, 6.3300), ("Honfleur", 49.4200, 0.2330),
    ("Dinan", 48.4540, -2.0420), ("Conques", 44.5990, 2.3970), ("Ouessant", 48.4570, -5.0960),
    ("Rungis", 48.7580, 2.3520), ("La Défense", 48.8920, 2.2370), ("Gare de Lyon", 48.8410, 2.3790),
    ("Marne-la-Vallée", 48.8700, 2.7800), ("Carnac", 47.5930, -3.0820), ("Loire à Tours", 47.3990, 0.6860),
    ("Avignon", 43.9530, 4.8060), ("Serre-Ponçon", 44.5270, 6.4000), ("Beaune", 47.0230, 4.8370),
    ("Landes", 44.2000, -0.8000), ("Mont-Blanc", 45.8330, 6.8640), ("Port-Vendres", 42.5180, 3.1070),
    ("Le Havre", 49.4900, 0.1070), ("Besançon", 47.2370, 6.0320), ("Saint-Étienne", 45.4400, 4.3870),
];

struct Zone {
    name: String,
    points: Vec<[f64; 2]>,
}

fn inside([x, y]: [f64; 2]) -> bool {
    let crossed = |k: usize| {
        let (a, b) = (FRANCE[k], FRANCE[(k + 1) % FRANCE.len()]);
        (a[1] <= y) != (b[1] <= y) && x < a[0] + (y - a[1]) / (b[1] - a[1]) * (b[0] - a[0])
    };
    (0..FRANCE.len()).filter(|&k| crossed(k)).count() % 2 == 1
}

/// Zone numéro `k` : une fois sur deux n'importe où, sinon près d'un lieu difficile.
fn zone(k: usize) -> Zone {
    let luck = |i: i64| hash(k as i64, i, 2026);
    let (name, [lon, lat]) = if k % 2 == 0 {
        let points = (0..).map(|i| [-4.9 + 13.1 * luck(100 + 2 * i), 42.3 + 8.9 * luck(101 + 2 * i)]);
        ("hasard", points.into_iter().find(|p| inside(*p)).unwrap())
    } else {
        let (name, lat, lon) = PLACES[k / 2 % PLACES.len()];
        (name, [lon + (luck(1) - 0.5) * 0.007, lat + (luck(2) - 0.5) * 0.005])
    };
    // De 3 à 7 coins, parfois rentrants, de 20 à 75 m du centre.
    let corners = 3 + (luck(3) * 4.99) as usize;
    let reach = 20. + 55. * luck(4);
    let points = (0..corners).map(|c| {
        let angle = (c as f64 + 0.8 * luck(10 + c as i64)) / corners as f64 * std::f64::consts::TAU;
        let r = reach * (0.55 + 0.45 * luck(20 + c as i64)) / 111_195.;
        [lon + r * angle.cos() / lat.to_radians().cos(), lat + r * angle.sin()]
    });
    Zone { name: format!("{k} {name} {lat:.5},{lon:.5}"), points: points.collect() }
}

/// Écrit même si la sortie des tests est capturée ; sur GitHub, devient une annotation.
fn tell(level: &str, text: &str) {
    let text = if std::env::var_os("GITHUB_ACTIONS").is_some() {
        format!("\n::{level}::{}\n", text.replace('%', "%25").replace('\n', "%0A"))
    } else {
        format!("{text}\n")
    };
    let _ = std::io::stdout().write_all(text.as_bytes());
}

/// Ce qui ne doit jamais arriver, quelle que soit la zone.
fn inspect(s: &Scene, reg: &Registry) -> Vec<String> {
    let mut bad = Vec::new();
    let mut note = |what: &str, n: usize| {
        if n > 0 {
            bad.push(format!("{what} ×{n}"));
        }
    };
    let n = s.columns.len();
    note("taille", (n != s.width * s.length) as usize);
    let (y0, y1) = s.y_range();
    let cols = || s.columns.iter().flatten();
    note("colonnes absentes", (cols().count() == 0) as usize);
    note("surface inconnue", cols().filter(|c| c.surface as usize >= s.surfaces.len()).count());
    note("flanc au-dessus du sol", cols().filter(|c| c.low > c.ground).count());
    note("eau sous le fond", cols().filter(|c| c.water.is_some_and(|w| w <= c.ground)).count());
    note("dalle inconnue", cols().filter(|c| c.slab.is_some_and(|k| k as usize >= s.surfaces.len())).count());
    note("dalle ou rambarde dans l'eau", cols().filter(|c| c.water.is_some() && (c.slab.is_some() || c.rail)).count());
    note("altitude folle", cols().filter(|c| !(-30..4900).contains(&c.ground)).count());
    note("couleur NaN", s.surfaces.iter().filter(|c| c.1.iter().any(|v| !v.is_finite())).count());
    let step = |i: usize, j: usize| match (s.columns[i], s.columns[j]) {
        (Some(a), Some(b)) => (a.ground - b.ground).abs(),
        _ => 0,
    };
    let cliffs = (0..n).filter(|&i| (i + 1) % s.width != 0 && step(i, i + 1) > 60).count();
    note("saut de plus de 60 blocs", cliffs);
    for (name, d) in [("maisons", &s.houses), ("arbres", &s.trees)] {
        note(&format!("{name} hors grille"), d.blocks.iter().filter(|b| b.1 >= n).count());
        // Une corniche ou un balcon dépasse d'un bloc ; au-delà, c'est une erreur.
        let near = |i: usize| {
            let (x, z) = ((i % s.width) as i32, (i / s.width) as i32);
            build::around([x, z], 1).any(|[x, z]| {
                let grid = x >= 0 && z >= 0 && x < s.width as i32 && z < s.length as i32;
                grid && s.columns[z as usize * s.width + x as usize].is_some()
            })
        };
        note(&format!("{name} hors zone"), d.blocks.iter().filter(|b| b.1 < n && !near(b.1)).count());
        note(&format!("{name} hors hauteur"), d.blocks.iter().filter(|b| b.0 < y0 || b.0 > y1).count());
        note(&format!("{name} en double"), d.blocks.windows(2).filter(|w| (w[0].0, w[0].1) >= (w[1].0, w[1].1)).count());
        note(&format!("{name} état inconnu"), d.blocks.iter().filter(|b| b.2 as usize >= d.states.len()).count());
        let buried = |b: &&(i32, usize, u16)| s.columns.get(b.1).copied().flatten().is_some_and(|c| b.0 < c.ground - 1);
        note(&format!("{name} sous terre"), d.blocks.iter().filter(buried).count());
    }
    let walls: std::collections::HashSet<(i32, usize)> = s.houses.blocks.iter().map(|b| (b.0, b.1)).collect();
    note("arbre dans un mur", s.trees.blocks.iter().filter(|b| walls.contains(&(b.0, b.1))).count());
    for state in s.surfaces.iter().map(|c| &c.0).chain(&s.houses.states).chain(&s.trees.states) {
        let (name, props) = parse_state_string(state);
        let geom = reg.geom(reg.state_id(&name, props));
        if geom.unknown || !geom.has_model && !geom.air {
            bad.push(format!("bloc inexistant {state}"));
        }
    }
    bad
}

/// Une zone de bout en bout : ligne de compte rendu, et anomalies.
fn attempt(zone: &Zone, reg: &Registry, catalog: &Catalog, sizes: &Mutex<[usize; 3]>) -> (String, Vec<String>) {
    let mut bad = Vec::new();
    let start = Instant::now();
    let run = || build::build(&zone.points, 0, Some(catalog), &|_, _| {});
    let scene = match job::run(Token::default(), run) {
        Outcome::Completed(s) => s,
        Outcome::Cancelled => return (format!("{} : annulée", zone.name), vec!["annulation".into()]),
        Outcome::Failed(e) => {
            let e = e.chars().take(160).collect::<String>();
            return (format!("{} : ÉCHEC {e}", zone.name), vec![e]);
        }
    };
    let cold = start.elapsed().as_secs_f64();
    bad.extend(inspect(&scene, reg));

    let mut new = Vec::new();
    let raw = schem::encode(&scene, None).unwrap();
    let packing = Instant::now();
    gzip::pack(&raw, &mut new).unwrap();
    let packing = packing.elapsed().as_secs_f64();
    let mut again = Vec::new();
    flate2::read::GzDecoder::new(&new[..]).read_to_end(&mut again).unwrap();
    if again != raw {
        bad.push("fichier illisible".into());
    }
    let mut zlib = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    zlib.write_all(&raw).unwrap();
    let mut sums = sizes.lock().unwrap();
    for (sum, n) in sums.iter_mut().zip([zlib.finish().unwrap().len(), new.len(), raw.len()]) {
        *sum += n;
    }
    drop(sums);

    // Deuxième passage : même entrée, même résultat.
    let start = Instant::now();
    match job::run(Token::default(), run) {
        Outcome::Completed(again) => {
            let mut twice = Vec::new();
            schem::write(&again, None, &mut twice).unwrap();
            let lost = |s: &Scene| s.photos.as_ref().map_or(0, |p| p.eligible - p.downloaded);
            if twice != new && lost(&scene) == 0 && scene.warnings.len() == again.warnings.len() {
                bad.push("résultat différent au second passage".into());
            }
        }
        _ => bad.push("échec au second passage".into()),
    }
    let hot = start.elapsed().as_secs_f64();
    let (y0, y1) = scene.y_range();
    let photos = scene.photos.as_ref().map_or("-".into(), |p| format!("{}/{}", p.downloaded, p.eligible));
    let wet = scene.columns.iter().flatten().filter(|c| c.water.is_some()).count();
    let mut line = format!(
        "{} : {}×{}×{} eau {} % bat {} (-{}) arb {} ph {photos} {cold:.0}s/{hot:.1}s {}k {packing:.1}s",
        zone.name,
        scene.width,
        y1 - y0 + 1,
        scene.length,
        100 * wet / scene.columns.len(),
        scene.buildings.len(),
        scene.ignored,
        scene.trees.count,
        new.len() / 1000,
    );
    for w in &scene.warnings {
        let _ = write!(line, " | {}", w.chars().take(70).collect::<String>());
    }
    (line, bad)
}

#[test]
#[ignore = "une demi-heure, et des milliers de demandes à des serveurs publics"]
fn zones_au_hasard() {
    let range = std::env::var("TERRAGEN_VAGUE").unwrap_or("0-47".into());
    let (first, last) = range.split_once('-').expect("première-dernière");
    let (first, last): (usize, usize) = (first.parse().unwrap(), last.parse().unwrap());
    // Où un calcul a paniqué : le message seul ne le dit pas.
    let places: &'static Mutex<Vec<String>> = Box::leak(Box::default());
    std::panic::set_hook(Box::new(move |info| places.lock().unwrap().push(info.to_string().replace('\n', " "))));

    if minecraft::find_jar().is_none() {
        minecraft::download_jar().unwrap();
    }
    let reg = minecraft::load_registry(&minecraft::find_jar().unwrap()).unwrap();
    let catalog = palette::catalog(&reg).unwrap();
    let (next, start) = (AtomicUsize::new(first), Instant::now());
    let results: Mutex<Vec<(usize, String, Vec<String>)>> = Mutex::default();
    let sizes = Mutex::new([0; 3]);
    // Deux à la fois : les limites de chaque serveur sont communes à tout le programme.
    std::thread::scope(|s| {
        for _ in 0..2 {
            s.spawn(|| {
                while start.elapsed().as_secs() < 25 * 60 {
                    let k = next.fetch_add(1, Ordering::Relaxed);
                    if k > last {
                        break;
                    }
                    let (line, bad) = attempt(&zone(k), &reg, &catalog, &sizes);
                    results.lock().unwrap().push((k, line, bad));
                }
            });
        }
    });
    let mut results = results.into_inner().unwrap();
    results.sort();
    for part in results.chunks(18) {
        tell("notice", &part.iter().map(|r| r.1.as_str()).collect::<Vec<_>>().join("\n"));
    }
    let [zlib, new, raw] = sizes.into_inner().unwrap();
    tell("notice", &format!("{} zones ; octets : zlib 9 {zlib}, nouveau {new}, brut {raw}", results.len()));
    let bad: Vec<String> = results.iter().filter(|r| !r.2.is_empty()).map(|r| format!("{} : {}", r.0, r.2.join(" ; "))).collect();
    let _ = std::panic::take_hook();
    for part in bad.chunks(18).chain(places.lock().unwrap().chunks(8)) {
        tell("warning", &part.join("\n"));
    }
}
