//! Palettes automatiques : à partir d'une teinte, les blocs du jeu les plus proches, du clair au sombre.

use crate::Result;
use crate::trees::Library;
use mc_exporter::assets::Texture;
use mc_exporter::registry::{Dir, Registry};
use std::fs::File;
use std::io::BufReader;

/// Couleur perceptuelle OKLab, sur une échelle 0-100.
pub type Lab = [f64; 3];

#[derive(Clone, Debug)]
pub struct Block {
    /// État complet, par exemple `minecraft:deepslate[axis=x]`.
    pub state: String,
    pub color: Lab,
    /// Écart de clarté entre pixels voisins : 0 = lisse.
    pub grain: f64,
    /// Relief à grande échelle (cadre, dessin) qui se répète visiblement une fois posé en surface.
    pub motif: f64,
    /// Même texture sur toutes les faces : utilisable en mur.
    pub uniform: bool,
}

/// Blocs qu'on ne pose jamais pour leur couleur : interactifs, techniques, lumineux, qui fondent,
/// se propagent ou s'oxydent. La laine reste réservée aux repères de chantier.
const EXCLUDED: &[&str] = &[
    "copper",
    "infested_",
    "waxed_",
    "_ore",
    "spawner",
    "sponge",
    "tnt",
    "_table",
    "bookshelf",
    "note_block",
    "jukebox",
    "lodestone",
    "bedrock",
    "reinforced_deepslate",
    "test_",
    "_wool",
    // Tout ce qui a la teinte d'une bûche existe en « wood », sans les cernes.
    "_log",
    "_stem",
    "mycelium",
    "magma",
    "glowstone",
    "sea_lantern",
    "shroomlight",
    "froglight",
    "crying_obsidian",
    "redstone",
    "target",
];

pub fn oklab(rgb: [f64; 3]) -> Lab {
    let [r, g, b] = rgb;
    let l = (0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b).cbrt();
    let m = (0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b).cbrt();
    let s = (0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b).cbrt();
    [
        100. * (0.2104542553 * l + 0.793617785 * m - 0.0040720468 * s),
        100. * (1.9779984951 * l - 2.428592205 * m + 0.4505937099 * s),
        100. * (0.0259040371 * l + 0.7827717662 * m - 0.808675766 * s),
    ]
}

pub fn linear(v: u8) -> f64 {
    let c = v as f64 / 255.;
    if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
}

/// Inverse d'`oklab`, borné aux couleurs affichables.
pub fn to_srgb(c: Lab) -> [u8; 3] {
    let [l, a, b] = c.map(|v| v / 100.);
    let x = (l + 0.396_337_777_4 * a + 0.215_803_757_3 * b).powi(3);
    let y = (l - 0.105_561_345_8 * a - 0.063_854_172_8 * b).powi(3);
    let z = (l - 0.089_484_177_5 * a - 1.291_485_548 * b).powi(3);
    let rgb = [
        4.076_741_662_1 * x - 3.307_711_591_3 * y + 0.230_969_929_2 * z,
        -1.268_438_004_6 * x + 2.609_757_401_1 * y - 0.341_319_396_5 * z,
        -0.004_196_086_3 * x - 0.703_418_614_7 * y + 1.707_614_701 * z,
    ];
    rgb.map(|v| {
        let v = v.clamp(0., 1.);
        let v = if v <= 0.003_130_8 { 12.92 * v } else { 1.055 * v.powf(1. / 2.4) - 0.055 };
        (v * 255.).round() as u8
    })
}

pub fn from_srgb(rgb: [u8; 3]) -> Lab {
    oklab(rgb.map(linear))
}

fn deviation(v: &[f64]) -> f64 {
    let mean = v.iter().sum::<f64>() / v.len() as f64;
    (v.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / v.len() as f64).sqrt()
}

/// Couleur moyenne (en lumière linéaire, comme l'œil la voit de loin), grain et motif d'une face.
fn measure(t: &Texture) -> Option<(Lab, f64, f64)> {
    let side = t.w as usize;
    if t.has_alpha || side < 16 || (t.h as usize) < side {
        return None;
    }
    let pixel = |x: usize, y: usize| -> [f64; 3] {
        let i = 4 * (y * side + x);
        std::array::from_fn(|k| linear(t.rgba[i + k]))
    };
    let average = |x0: usize, y0: usize, size: usize| -> [f64; 3] {
        let mut sum = [0.; 3];
        for y in y0..y0 + size {
            for x in x0..x0 + size {
                let p = pixel(x, y);
                (0..3).for_each(|k| sum[k] += p[k]);
            }
        }
        sum.map(|v| v / (size * size) as f64)
    };
    let lightness = |cell: usize| -> Vec<f64> {
        let n = side / cell;
        (0..n * n).map(|i| oklab(average(i % n * cell, i / n * cell, cell))[0]).collect()
    };
    let rows: Vec<f64> = lightness(side / 16);
    // Lignes et colonnes entières : fait ressortir cadres, joints et planches.
    let row = |i: usize| (0..16).map(|k| rows[i * 16 + k]).sum::<f64>() / 16.;
    let column = |i: usize| (0..16).map(|k| rows[k * 16 + i]).sum::<f64>() / 16.;
    let lines =
        deviation(&(0..16).map(row).collect::<Vec<_>>()).max(deviation(&(0..16).map(column).collect::<Vec<_>>()));
    // Anneaux concentriques : cernes d'une bûche coupée, écorce autour.
    let ring = |r: usize| {
        let cells: Vec<f64> =
            (0..256).filter(|i| (i % 16).min(15 - i % 16).min(i / 16).min(15 - i / 16) == r).map(|i| rows[i]).collect();
        cells.iter().sum::<f64>() / cells.len() as f64
    };
    let rings = deviation(&(0..8).map(ring).collect::<Vec<_>>());
    let motif = lines.max(rings).max(deviation(&lightness(side / 4)));
    Some((oklab(average(0, 0, side)), deviation(&rows), motif))
}

/// Prairie de Luke, du plus vert au plus terreux : un seul dégradé.
const MEADOW: [(&str, &str); 8] = [
    ("moss_block", "moss_block"),
    ("green_concrete_powder", "green_concrete_powder"),
    ("lime_terracotta", "lime_terracotta"),
    ("bamboo_block[axis=y]", "bamboo_block_top"),
    ("dirt_path", "dirt_path_top"),
    ("beehive[facing=north,honey_level=0]", "beehive_end"),
    ("oak_planks", "oak_planks"),
    ("stripped_jungle_wood[axis=y]", "stripped_jungle_log"),
];

pub struct Catalog {
    /// Blocs choisis pour leur couleur.
    pub blocks: Vec<Block>,
    /// Blocs dont seuls les quatre côtés sont pareils (grès, os, champignon), avec la couleur du côté : pour les murs.
    pub sides: Vec<Block>,
    /// Dégradé de l'herbe, dans l'ordre.
    pub meadow: Vec<Block>,
    /// Escaliers, sans leurs propriétés.
    pub stairs: Vec<Block>,
    /// Dalles, sans leurs propriétés.
    pub slabs: Vec<Block>,
    /// Murets, sans leurs propriétés.
    pub walls: Vec<Block>,
    /// Trappes, sans leurs propriétés.
    pub trapdoors: Vec<Block>,
    /// `None` : pas d'arbres.
    pub trees: Option<Library>,
}

fn meadow(reg: &Registry) -> Result<Vec<Block>> {
    let read = |(state, texture): &(&str, &str)| {
        let texture = reg.assets.texture(&format!("minecraft:block/{texture}"));
        let (color, grain, motif) =
            texture.and_then(|t| measure(&t)).ok_or(format!("{state} : texture introuvable"))?;
        Ok(Block { state: format!("minecraft:{state}"), color, grain, motif, uniform: false })
    };
    MEADOW.iter().map(read).collect()
}

const STAIRS: [(&str, &str); 4] =
    [("facing", "north"), ("half", "bottom"), ("shape", "straight"), ("waterlogged", "false")];
const TRAPDOOR: [(&str, &str); 5] =
    [("facing", "north"), ("half", "bottom"), ("open", "false"), ("powered", "false"), ("waterlogged", "false")];
const WALL: [(&str, &str); 6] = [
    ("east", "none"),
    ("north", "none"),
    ("south", "none"),
    ("up", "true"),
    ("waterlogged", "false"),
    ("west", "none"),
];
const SLAB: [(&str, &str); 2] = [("type", "bottom"), ("waterlogged", "false")];

/// Escaliers ou dalles du jeu, avec la couleur de leur dessus.
fn partial(reg: &Registry, names: &[String], suffix: &str, props: &[(&str, &str)]) -> Vec<Block> {
    let usable = |id: &&String| id.ends_with(suffix) && !EXCLUDED.iter().any(|e| id.contains(*e));
    let read = |id: &String| {
        let props = props.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let geom = reg.geom(reg.state_id(&format!("minecraft:{id}"), props));
        let mut quads = geom.parts.iter().filter_map(|p| p.first()).flat_map(|v| &v.1);
        let top = quads.find(|q| q.pos[0][1] > 0. && q.pos.iter().all(|p| p[1] == q.pos[0][1]))?;
        let (color, grain, motif) = measure(&*reg.assets.texture(&reg.tex_name(top.tex))?)?;
        Some(Block { state: format!("minecraft:{id}"), color, grain, motif, uniform: false })
    };
    names.iter().filter(usable).filter_map(read).collect()
}

/// Cubes que `catalog` ne peut pas prendre parce que leur dessus diffère, mais qui font de bons murs.
fn sides(reg: &Registry, names: &[String], known: &[Block]) -> Vec<Block> {
    let read = |id: &String| {
        let mushroom = id.contains("mushroom_");
        if !mushroom && EXCLUDED.iter().any(|e| id.contains(*e)) {
            return None;
        }
        let json = reg.assets.json(&format!("assets/minecraft/blockstates/{id}.json"))?;
        let key = match json["variants"].as_object() {
            Some(v) if v.contains_key("") => "",
            Some(v) if v.contains_key("axis=y") => "axis=y",
            None if mushroom => "down=true,east=true,north=true,south=true,up=true,west=true",
            _ => return None,
        };
        let state = if key.is_empty() { format!("minecraft:{id}") } else { format!("minecraft:{id}[{key}]") };
        if known.iter().any(|b| b.uniform && b.state.split('[').next() == state.split('[').next()) {
            return None;
        }
        let props = key.split(',').filter_map(|p| p.split_once('=')).map(|(k, v)| (k.into(), v.into())).collect();
        let geom = reg.geom(reg.state_id(&format!("minecraft:{id}"), props));
        if !geom.full || geom.be || geom.unknown {
            return None;
        }
        let quads: Vec<_> = geom.parts.iter().filter_map(|p| p.first()).flat_map(|v| &v.1).collect();
        let mut around = quads.iter().filter(|q| !matches!(q.dir, Some(Dir::Up | Dir::Down)));
        let first = around.next()?;
        let biome = reg.biome_colors(reg.biome_id("minecraft:plains"));
        if around.any(|q| q.tex != first.tex) || first.tint.color(&biome).is_some() {
            return None;
        }
        let (color, grain, motif) = measure(&*reg.assets.texture(&reg.tex_name(first.tex))?)?;
        Some(Block { state, color, grain, motif, uniform: true })
    };
    names.iter().filter_map(read).collect()
}

/// Tous les cubes pleins utilisables, vus du dessus, avec chaque orientation distincte.
pub fn catalog(reg: &Registry) -> Result<Catalog> {
    let mut blocks: Vec<(u32, Block)> = Vec::new();
    let biome = reg.biome_colors(reg.biome_id("minecraft:plains"));
    let jar = zip::ZipArchive::new(BufReader::new(File::open(&reg.assets.jar_path)?))?;
    let mut names: Vec<String> = jar
        .file_names()
        .filter_map(|f| Some(f.ok()?.strip_prefix("assets/minecraft/blockstates/")?.strip_suffix(".json")?.to_string()))
        .collect();
    names.sort();
    for id in &names {
        if id == "ice" || EXCLUDED.iter().any(|e| id.contains(*e)) {
            continue;
        }
        let Some(json) = reg.assets.json(&format!("assets/minecraft/blockstates/{id}.json")) else { continue };
        let Some(variants) = json["variants"].as_object() else { continue };
        for key in variants.keys() {
            // Seules propriétés acceptées ; four, piston, terre cuite émaillée… sont ainsi écartés.
            let props: Vec<(String, String)> = match key.as_str() {
                "" => vec![],
                "snowy=false" => vec![("snowy".into(), "false".into())],
                k if k.starts_with("axis=") && !k.contains(',') => vec![("axis".into(), k[5..].into())],
                _ => continue,
            };
            let geom = reg.geom(reg.state_id(&format!("minecraft:{id}"), props));
            if !geom.full || geom.be || geom.unknown {
                continue;
            }
            let quads = geom.parts.iter().filter_map(|p| p.first()).flat_map(|v| &v.1);
            let Some(top) = quads.into_iter().find(|q| q.dir == Some(Dir::Up)) else { continue };
            // La couleur de l'herbe change avec le biome de la map : impossible de compter dessus.
            if top.tint.color(&biome).is_some() {
                continue;
            }
            if blocks.iter().any(|b| b.0 == top.tex) {
                continue;
            }
            let Some(texture) = reg.assets.texture(&reg.tex_name(top.tex)) else { continue };
            let Some((color, grain, motif)) = measure(&texture) else { continue };
            let uniform = geom.parts.iter().filter_map(|p| p.first()).flat_map(|v| &v.1).all(|q| q.tex == top.tex);
            let state = if key.is_empty() { format!("minecraft:{id}") } else { format!("minecraft:{id}[{key}]") };
            blocks.push((top.tex, Block { state, color, grain, motif, uniform }));
        }
    }
    let blocks: Vec<Block> = blocks.into_iter().map(|b| b.1).collect();
    if blocks.is_empty() {
        return Err("aucun bloc lisible dans ce jar Minecraft".into());
    }
    let sides = sides(reg, &names, &blocks);
    let exists = |id: &str| names.binary_search_by(|n| n.as_str().cmp(id.trim_start_matches("minecraft:"))).is_ok();
    Ok(Catalog {
        blocks,
        sides,
        meadow: meadow(reg)?,
        stairs: partial(reg, &names, "_stairs", &STAIRS),
        slabs: partial(reg, &names, "_slab", &SLAB),
        walls: partial(reg, &names, "_wall", &WALL),
        trapdoors: partial(reg, &names, "_trapdoor", &TRAPDOOR),
        trees: Some(Library::load(exists)?),
    })
}

/// `count` blocs au plus, répartis sur `spread` points de clarté autour de la teinte, du clair au sombre.
/// `grain` : grain recherché, quand le revêtement est connu.
pub fn ramp<'a>(blocks: &[&'a Block], target: Lab, spread: f64, count: usize, grain: Option<f64>) -> Vec<&'a Block> {
    // La dominante de couleur se remarque plus qu'un écart de clarté, et un motif trop marqué trahit le quadrillage.
    let cost = |b: &Block, light: f64| {
        let hue = (b.color[1] - target[1]).hypot(b.color[2] - target[2]);
        let texture = grain.map_or(0., |g| (0.6 * (b.grain - g)).powi(2));
        (b.color[0] - light).powi(2) + (2.5 * hue).powi(2) + (2.5 * (b.motif - 5.2).max(0.)).powi(2) + texture
    };
    let mut chosen: Vec<&Block> = Vec::new();
    for i in 0..count {
        let step = if count > 1 { i as f64 / (count - 1) as f64 - 0.5 } else { 0. };
        let light = target[0] - step * spread;
        let free = blocks.iter().filter(|b| !chosen.iter().any(|c| c.state == b.state));
        let best = free.min_by(|a, b| cost(a, light).total_cmp(&cost(b, light)));
        // Mieux vaut une palette courte qu'un bloc qui jure, mais jamais vide.
        if let Some(b) = best.filter(|b| chosen.is_empty() || cost(b, light) < 60.) {
            chosen.push(b);
        }
    }
    chosen.sort_by(|a, b| b.color[0].total_cmp(&a.color[0]));
    chosen
}

/// Dégradé d'une même teinte, du plus sombre au plus clair, en `count` pas réguliers de `step` points de clarté.
/// Les blocs sont choisis ensemble : deux voisins doivent se ressembler en couleur comme en texture.
pub fn shades(blocks: &[Block], target: Lab, step: f64, count: usize) -> Vec<&Block> {
    let gap = |a: &Lab, b: &Lab| (a[1] - b[1]).hypot(a[2] - b[2]);
    let usable: Vec<&Block> = blocks.iter().filter(|b| b.uniform && gap(&b.color, &target) < 4.).collect();
    let alone = |b: &Block, i: usize| {
        let light = target[0] + (i as f64 - (count - 1) as f64 / 2.) * step;
        (b.color[0] - light).powi(2) + (4. * gap(&b.color, &target)).powi(2) + (2. * (b.motif - 4.5).max(0.)).powi(2)
    };
    let pair = |a: &Block, b: &Block| {
        let rise = b.color[0] - a.color[0];
        if rise < 0.5 * step {
            return f64::MAX;
        }
        (2. * (rise - step)).powi(2) + (6. * gap(&a.color, &b.color)).powi(2) + (0.5 * (a.grain - b.grain)).powi(2)
    };
    // Meilleure suite finissant par chaque bloc, allongée d'un bloc à la fois.
    let mut best: Vec<(f64, Vec<&Block>)> = usable.iter().map(|b| (alone(b, 0), vec![*b])).collect();
    for i in 1..count {
        best = usable
            .iter()
            .filter_map(|b| {
                let cost = |s: &(f64, Vec<&Block>)| s.0 + pair(s.1[i - 1], b);
                let before = best.iter().min_by(|x, y| cost(x).total_cmp(&cost(y))).filter(|s| cost(s) < f64::MAX)?;
                Some((cost(before) + alone(b, i), before.1.iter().copied().chain([*b]).collect()))
            })
            .collect();
    }
    best.into_iter().min_by(|a, b| a.0.total_cmp(&b.0)).map(|s| s.1).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srgb_round_trip() {
        for c in [[0, 0, 0], [255, 255, 255], [180, 30, 40], [200, 190, 170]] {
            let back = to_srgb(from_srgb(c));
            assert!((0..3).all(|k| back[k].abs_diff(c[k]) <= 1), "{c:?} {back:?}");
        }
    }
}
