//! Sonde temporaire : vues rendues et écart JPEG / PNG de la photo aérienne.

use mc_exporter::mesh::{ExportOptions, Progress, Selection, build_mesh};
use mc_exporter::{schem, world::Source};
use std::sync::Arc;
use terragen::{Result, minecraft};

const W: usize = 1800;
const H: usize = 1000;

fn vue(args: &[String]) -> Result<()> {
    let reg = minecraft::load_registry(&minecraft::find_jar().ok_or("jar introuvable")?)?;
    let s = schem::load(std::path::Path::new(&args[0]), &reg)?;
    let size = s.size;
    let sel = Selection { x0: 0, y0: 0, z0: 0, x1: size[0] - 1, y1: size[1] - 1, z1: size[2] - 1 };
    let opts = ExportOptions {
        clouds: false,
        render_entities: false,
        download_skins: false,
        ambient_occlusion: true,
        ..Default::default()
    };
    let mesh = build_mesh(&reg, &Source::Mem(Arc::new(s.world)), sel, &opts, &Progress::new())?;
    let (yaw, pitch) = (args[2].parse::<f32>()?.to_radians(), args[3].parse::<f32>()?.to_radians());
    let zoom: f32 = args.get(4).map_or(Ok(1.), |z| z.parse())?;

    let at = |k: usize| args.get(5 + k).and_then(|v| v.parse().ok()).unwrap_or(size[k] as f32 / 2.);
    let center = [at(0), at(1), at(2)];
    // Repère de la caméra : droite, haut, profondeur.
    let view = |p: [f32; 3]| {
        let d: [f32; 3] = std::array::from_fn(|k| p[k] - center[k]);
        let (x, z) = (d[0] * yaw.cos() + d[2] * yaw.sin(), -d[0] * yaw.sin() + d[2] * yaw.cos());
        [x, d[1] * pitch.cos() - z * pitch.sin(), -(z * pitch.cos() + d[1] * pitch.sin())]
    };
    // Vue sans perspective, cadrée sur l'objet.
    let mut half = [0f32; 2];
    for k in 0..8 {
        let v = view(std::array::from_fn(|a| if k >> a & 1 == 1 { size[a] as f32 } else { 0. }));
        (0..2).for_each(|a| half[a] = half[a].max(v[a].abs()));
    }
    let scale = zoom * 0.96 * (W as f32 / 2. / half[0]).min(H as f32 / 2. / half[1]);

    let mut depth = vec![f32::MAX; W * H];
    let mut image = image::RgbImage::from_pixel(W as u32, H as u32, image::Rgb([150, 185, 225]));
    let mut quads: Vec<_> =
        mesh.quads.iter().filter_map(|q| Some((q, reg.assets.texture(&reg.tex_name(q.mat.tex))?))).collect();
    // Le verre se dessine après le reste, du plus loin au plus près.
    let far = |p: &[[f32; 3]; 4]| p.iter().map(|p| view(*p)[2]).sum::<f32>();
    quads.sort_by(|a, b| {
        let key = |t: bool, p| if t { -far(p) } else { f32::MIN };
        a.1.translucent
            .cmp(&b.1.translucent)
            .then(key(a.1.translucent, &a.0.pos).total_cmp(&key(b.1.translucent, &b.0.pos)))
    });
    let near: f32 = args.get(8).map_or(Ok(f32::MAX), |v| v.parse())?;
    for (q, texture) in quads {
        if q.pos.iter().any(|p| view(*p)[2] < -near) {
            continue;
        }
        let p = q.pos.map(view).map(|v| [W as f32 / 2. + v[0] * scale, H as f32 / 2. - v[1] * scale, v[2]]);
        let side = |a: usize, b: usize| -> [f32; 3] { std::array::from_fn(|k| q.pos[b][k] - q.pos[a][k]) };
        let (u, v) = (side(0, 1), side(0, 2));
        let n = [u[1] * v[2] - u[2] * v[1], u[2] * v[0] - u[0] * v[2], u[0] * v[1] - u[1] * v[0]];
        let axis = (0..3).max_by(|&a, &b| n[a].abs().total_cmp(&n[b].abs())).unwrap();
        // Mêmes ombres de face que le jeu.
        let face = [0.6, if n[1] < 0. { 0.5 } else { 1. }, 0.8][axis];
        for t in [[0, 1, 2], [0, 2, 3]] {
            let [a, b, c] = t.map(|k| p[k]);
            let area = (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]);
            if area.abs() < 1e-6 {
                continue;
            }
            let span = |k: usize, max: usize| {
                let (lo, hi) = (a[k].min(b[k]).min(c[k]), a[k].max(b[k]).max(c[k]));
                (lo.floor().max(0.) as usize, (hi.ceil().max(0.) as usize).min(max))
            };
            let (xs, ys) = (span(0, W), span(1, H));
            for y in ys.0..ys.1 {
                for x in xs.0..xs.1 {
                    let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
                    let w1 = ((px - a[0]) * (c[1] - a[1]) - (py - a[1]) * (c[0] - a[0])) / area;
                    let w2 = ((b[0] - a[0]) * (py - a[1]) - (b[1] - a[1]) * (px - a[0])) / area;
                    let w = [1. - w1 - w2, w1, w2];
                    if w.iter().any(|v| *v < -1e-4) {
                        continue;
                    }
                    let z = w[0] * a[2] + w[1] * b[2] + w[2] * c[2];
                    if z >= depth[y * W + x] {
                        continue;
                    }
                    let mix = |f: &dyn Fn(usize) -> f32| (0..3).map(|k| w[k] * f(t[k])).sum::<f32>();
                    let (tu, tv) = (mix(&|k| q.uv[k][0]).rem_euclid(1.), (1. - mix(&|k| q.uv[k][1])).rem_euclid(1.));
                    let side = texture.w.min(texture.h);
                    let at = |v: f32, n: u32| ((v * n as f32) as u32).min(n - 1);
                    let i = 4 * (at(tv, side) * texture.w + at(tu, texture.w)) as usize;
                    let alpha = texture.rgba[i + 3] as f32 / 255.;
                    if alpha < 0.1 {
                        continue;
                    }
                    let alpha = if texture.translucent { alpha } else { 1. };
                    let light = face * mix(&|k| q.light[k] as f32) / 255.;
                    let tint = q.mat.tint.unwrap_or([255; 3]);
                    let pixel = image.get_pixel_mut(x as u32, y as u32);
                    for k in 0..3 {
                        let color = texture.rgba[i + k] as f32 * tint[k] as f32 / 255. * light;
                        pixel.0[k] = (color * alpha + pixel.0[k] as f32 * (1. - alpha)) as u8;
                    }
                    if !texture.translucent {
                        depth[y * W + x] = z;
                    }
                }
            }
        }
    }
    image.save(&args[1])?;
    Ok(())
}

use std::io::Write as _;
use terragen::{app, build, ign, net, palette};

fn tell(level: &str, text: &str) {
    let text = format!("\n::{level}::{}\n", text.replace('%', "%25").replace('\n', "%0A"));
    let _ = std::io::stdout().write_all(text.as_bytes());
}

fn send(name: &str, data: &[u8], next: &mut std::vec::IntoIter<&str>) {
    const DIGITS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::new();
    for c in data.chunks(3) {
        let v = c.iter().fold(0u32, |v, b| v << 8 | *b as u32) << (8 * (3 - c.len()));
        (0..4).for_each(|k| text.push(if k > c.len() { '=' } else { DIGITS[(v >> (18 - 6 * k) & 63) as usize] as char }));
    }
    let total = text.len().div_ceil(3900);
    for (k, part) in text.as_bytes().chunks(3900).enumerate() {
        tell(next.next().unwrap_or("notice"), &format!("FICHIER {name} {k}/{total} {}", String::from_utf8_lossy(part)));
    }
}

fn compare() -> Result<String> {
    let [x, y] = [260_340.0f64, 6_249_700.0f64];
    let px = 0.2 / 48.8868f64.to_radians().cos();
    let get = |format: &str| -> Result<(image::RgbImage, usize)> {
        let url = format!(
            "https://data.geopf.fr/wms-r/wms?SERVICE=WMS&VERSION=1.3.0&REQUEST=GetMap&LAYERS=ORTHOIMAGERY.ORTHOPHOTOS&STYLES=&CRS=EPSG:3857&BBOX={x},{y},{},{}&WIDTH=1000&HEIGHT=1000&FORMAT={format}",
            x + 1000. * px, y + 1000. * px
        );
        let data = net::fetch(&url, net::Kind::Image)?;
        Ok((image::load_from_memory(&data)?.to_rgb8(), data.len()))
    };
    let ((png, a), (jpeg, b)) = (get("image/png")?, get("image/jpeg")?);
    let mut gaps: Vec<f64> = Vec::new();
    for v in 0..200u32 {
        for u in 0..200u32 {
            let mean = |i: &image::RgbImage| {
                let mut s = [0f64; 3];
                (0..25).for_each(|k| (0..3).for_each(|c| s[c] += i.get_pixel(5 * u + k % 5, 5 * v + k / 5).0[c] as f64 / 25.));
                palette::from_srgb(s.map(|v| v.round() as u8))
            };
            let (p, q) = (mean(&png), mean(&jpeg));
            gaps.push((0..3).map(|k| (p[k] - q[k]).powi(2)).sum::<f64>().sqrt());
        }
    }
    gaps.sort_by(f64::total_cmp);
    let mean = gaps.iter().sum::<f64>() / gaps.len() as f64;
    Ok(format!("photo aérienne 1000×1000 : PNG {a} o, JPEG {b} o ; écart Lab par bloc : moyen {mean:.2}, médian {:.2}, 99 % {:.2}, max {:.2}", gaps[20000], gaps[39600], gaps[39999]))
}

#[test]
fn images() {
    if minecraft::find_jar().is_none() {
        minecraft::download_jar().unwrap();
    }
    let reg = minecraft::load_registry(&minecraft::find_jar().unwrap()).unwrap();
    let _ = (build::build, ign::locate);
    let folder = std::env::temp_dir();
    let windows = cfg!(windows);
    let zone = if windows {
        [[2.3385, 48.8862], [2.3405, 48.8862], [2.3405, 48.8874], [2.3385, 48.8874]]
    } else {
        [[2.3300, 48.8700], [2.3316, 48.8700], [2.3316, 48.8711], [2.3300, 48.8711]]
    };
    let schem = folder.join("vue.schem");
    app::generate(&zone, 0, Some(&reg), &schem, true, &|_, _| {}).unwrap();
    let views: &[(&str, &str, &str, &str, usize)] =
        if windows { &[("ensemble", "35", "35", "1", 38_000), ("pres", "35", "20", "3.2", 38_000)] } else { &[("opera", "35", "30", "1.6", 26_000)] };
    let levels: Vec<&str> = if windows { [["warning"; 9], ["error"; 9], ["notice"; 9]].concat() } else { vec!["error"; 9] };
    let mut levels = levels.into_iter();
    for (name, yaw, pitch, zoom, most) in views {
        let png = folder.join("vue.png");
        let args = [schem.to_str().unwrap(), png.to_str().unwrap(), yaw, pitch, zoom].map(str::to_string);
        vue(&args).unwrap();
        let big = image::open(&png).unwrap().to_rgb8();
        let small = image::imageops::resize(&big, 1000, 555, image::imageops::FilterType::Triangle);
        let jpeg = |q: u8| {
            let mut out = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, q).encode_image(&small).unwrap();
            out
        };
        let best = (1..=16).rev().map(|q| jpeg(5 * q)).find(|d| d.len() <= *most).unwrap_or_else(|| jpeg(3));
        send(name, &best, &mut levels);
    }
    if windows {
        tell("notice", &compare().unwrap_or_else(|e| e.to_string()));
    }
}
