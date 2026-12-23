//! Banc d'essai sur les vraies données : temps, réseau, mémoire et empreinte du résultat, cache froid puis chaud.
//! Les empreintes séparent sol, arbres et bâtiments, pour comparer deux versions du calcul.
//!
//! `cargo test --release --test mesures -- --ignored --nocapture`

use mc_exporter::registry::Registry;
use sha1::{Digest, Sha1};
use std::io::Write as _;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use terragen::build::{self, Scene};
use terragen::job::{self, Outcome, Token};
use terragen::trees::Decor;
use terragen::{app, minecraft, palette, schem, trace};

const ZONES: [(&str, [[f64; 2]; 4]); 2] = [
    ("Montmartre", [[2.3385, 48.8862], [2.3405, 48.8862], [2.3405, 48.8874], [2.3385, 48.8874]]),
    ("Sacré-Cœur", [[2.3418, 48.8846], [2.3444, 48.8846], [2.3444, 48.8876], [2.3418, 48.8876]]),
];

/// Écrit même si la sortie des tests est capturée ; sur GitHub, devient une annotation.
fn tell(text: &str) {
    let text = if std::env::var_os("GITHUB_ACTIONS").is_some() {
        format!("\n::notice::{}\n", text.replace('%', "%25").replace('\n', "%0A"))
    } else {
        format!("{text}\n")
    };
    let _ = std::io::stdout().write_all(text.as_bytes());
}

/// Temps de calcul cumulé (s) et pic de mémoire (Mo) du programme, sous Linux.
fn usage() -> (f64, f64) {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let after = stat.rsplit(')').next().unwrap_or("").split_whitespace().collect::<Vec<_>>();
    let ticks = |k: usize| after.get(k).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.);
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let peak = status.lines().find_map(|l| l.strip_prefix("VmHWM:")?.split_whitespace().next()?.parse::<f64>().ok());
    ((ticks(11) + ticks(12)) / 100., peak.unwrap_or(0.) / 1024.)
}

fn short(text: &str) -> String {
    Sha1::digest(text).iter().take(5).map(|b| format!("{b:02x}")).collect()
}

fn decor(d: &Decor) -> String {
    let blocks: Vec<String> = d.blocks.iter().map(|b| format!("{} {} {}", b.0, b.1, d.states[b.2 as usize])).collect();
    short(&blocks.join("\n"))
}

/// Sol, arbres, bâtiments.
fn prints(s: &Scene) -> [String; 3] {
    let name = |k: u16| s.surfaces[k as usize].0.as_str();
    let columns = s.columns.iter().map(|c| {
        c.map_or(String::new(), |c| {
            let slab = c.slab.map(name);
            format!("{} {} {:?} {} {} {} {slab:?}", c.ground, name(c.surface), c.water, c.low, c.retaining, c.rail)
        })
    });
    [short(&columns.collect::<Vec<_>>().join("\n")), decor(&s.trees), decor(&s.houses)]
}

/// Annule à divers moments, cache chaud : délai d'arrêt, et ni résultat ni fichier temporaire laissés derrière.
fn cancels(zone: &[[f64; 2]], reg: &Registry) -> String {
    let path = std::env::temp_dir().join("terragen-annule/zone.schem");
    let tries = [50, 200, 500, 1000, 1500, 2000, 3000].map(|after| {
        let _ = std::fs::remove_file(&path);
        let (token, asked) = (Token::default(), Mutex::new(None));
        let (outcome, end) = std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(after));
                *asked.lock().unwrap() = Some(Instant::now());
                token.cancel();
            });
            let run = || app::generate(zone, 0, Some(reg), &path, true, &|_, _| {});
            (job::run(token.clone(), run), Instant::now())
        });
        let delay = end.saturating_duration_since(asked.lock().unwrap().unwrap()).as_millis();
        let left = std::fs::read_dir(path.parent().unwrap()).map_or(0, |d| d.count());
        match outcome {
            Outcome::Completed(_) => format!("à {after} ms : déjà terminé, {left} fichier"),
            Outcome::Cancelled => {
                assert_eq!(left, 0);
                format!("à {after} ms : arrêté en {delay} ms, {left} fichier")
            }
            Outcome::Failed(e) => panic!("{e}"),
        }
    });
    tries.join("\n")
}

#[test]
#[ignore = "plusieurs minutes, et des centaines de demandes à des serveurs publics"]
fn zones_de_reference() {
    if minecraft::find_jar().is_none() {
        minecraft::download_jar().unwrap();
    }
    let reg = minecraft::load_registry(&minecraft::find_jar().unwrap()).unwrap();
    let catalog = palette::catalog(&reg).unwrap();
    let cores = std::thread::available_parallelism().map_or(0, |n| n.get());
    for (name, zone) in ZONES {
        // Froid une fois, puis chaud jusqu'à ne plus rien télécharger : seul ce dernier passage est comparable.
        for pass in 0..12 {
            trace::take();
            // Remet à zéro le pic de mémoire.
            let _ = std::fs::write("/proc/self/clear_refs", "5");
            let steps: Mutex<Vec<(String, Instant)>> = Mutex::default();
            let report = |step: &str, _: &str| {
                if step == terragen::progress::PHOTOS {
                    return;
                }
                let mut steps = steps.lock().unwrap();
                if steps.last().is_none_or(|s| s.0 != step) {
                    steps.push((step.to_string(), Instant::now()));
                }
            };
            let (cpu, start) = (usage().0, Instant::now());
            let scene = build::build(&zone, 0, Some(&catalog), &report);
            let (wall, (end, peak)) = (start.elapsed().as_secs_f64(), usage());
            let stats = trace::take();
            let settled = !stats.keys().any(|k| k.starts_with("attente"));
            let state = if pass == 0 { "FROID" } else if settled { "CHAUD COMPLET" } else { "chaud incomplet" };
            let mut text = format!(
                "{name}, {state} (passage {pass}), {cores} cœurs : {wall:.2} s, CPU {:.2} s, {peak:.0} Mo",
                end - cpu
            );
            match &scene {
                Ok(s) => {
                    let write = Instant::now();
                    let mut raw = Vec::new();
                    schem::write(s, None, &mut raw).unwrap();
                    text += &format!(
                        " ; .schem {:.2} s, {} o\nempreintes sol, arbres, bâtiments {:?}\n{}",
                        write.elapsed().as_secs_f64(),
                        raw.len(),
                        prints(s),
                        s.warnings.iter().cloned().chain(s.photos.iter().map(|p| p.to_string())).collect::<Vec<_>>().join(" | ")
                    );
                }
                Err(e) => text += &format!("\nÉCHEC : {e}"),
            }
            if pass > 0 && !settled {
                println!("{text}");
                continue;
            }
            let steps = steps.into_inner().unwrap();
            for (k, (step, at)) in steps.iter().enumerate() {
                let next = steps.get(k + 1).map_or(wall, |s| (s.1 - start).as_secs_f64());
                let took = next - (*at - start).as_secs_f64();
                if took > 0.02 {
                    text += &format!("\n[{took:.2}] {step}");
                }
            }
            tell(&text);
            let lines: Vec<String> = stats
                .iter()
                .map(|(what, s)| {
                    let what = what.replace("_ELEVATION.ELEVATIONGRIDCOVERAGE.WGS84G", "");
                    let (sum, max, size) = (s.seconds, s.longest, s.bytes as f64 / 1e6);
                    format!("{what} : {}x {}ko {sum:.2}s max {max:.2}s {size:.1}Mo", s.count, s.failed)
                })
                .collect();
            tell(&format!("{name}, {state}\n{}", lines.join("\n")));
            if settled {
                tell(&format!("{name}, annulations\n{}", cancels(&zone, &reg)));
                break;
            }
        }
    }
}
