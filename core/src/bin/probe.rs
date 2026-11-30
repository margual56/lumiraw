//! Develop a raw natively, the same way the wasm build does, and print what
//! every stage decided.
//!
//!     probe <raw> [out.png] [long_edge] [settings.json]
//!
//! Several raws joined with `+` are merged as a bracket first.
use lumiraw_core::{develop::Development, grade::Settings, lensdb::Database, merge, output};
use std::time::Instant;

fn main() {
    let mut args = std::env::args().skip(1);
    let path = args.next().expect("usage: probe <raw> [out.png] [long_edge] [settings.json]");
    let out_path = args.next().unwrap_or_else(|| "out.png".into());
    let long_edge: Option<usize> = args.next().and_then(|s| s.parse().ok());
    let settings = match args.next() {
        Some(p) => {
            let text = std::fs::read_to_string(&p).expect("read settings");
            Settings::from_json(&serde_json::from_str(&text).expect("settings json"))
        }
        None => Settings::default(),
    };

    let db_bytes = ["web/src/lib/wasm/lensfun.json", "../web/src/lib/wasm/lensfun.json",
                    "../../web/src/lib/wasm/lensfun.json"]
        .iter()
        .find_map(|p| std::fs::read(p).ok());
    let db = db_bytes.as_ref().and_then(|b| Database::parse(b).ok());
    match db.as_ref() {
        Some(d) => println!("database: {} calibrated lenses", d.lenses.len()),
        None => println!("database: MISSING (no lens correction)"),
    }

    let t0 = Instant::now();
    let read = |path: &str| std::fs::read(path).expect("read");
    let mut dev = if path.contains('+') {
        let frames: Vec<_> = path.split('+')
            .map(|p| merge::Frame::open(p, &read(p)).expect("open")).collect();
        let (image, notes) = merge::merge(&frames, merge::Options::default()).expect("merge");
        println!("merged: stops {:?} shifts {:?} ghosted {:.4} uncovered {:.5} findings {:?}",
                 notes.stops, notes.shifts, notes.ghosted, notes.uncovered, notes.findings);
        let exif = frames[notes.reference].exif.clone();
        Development::from_frame("merged", image, merge::merged_meta(&frames, &notes), exif,
                                db.as_ref())
    } else {
        Development::open(&path, &read(&path), db.as_ref()).expect("open")
    };
    println!("decode {:.2}s -> {}x{}", t0.elapsed().as_secs_f32(), dev.width(), dev.height());
    println!("describe {}", dev.describe());
    println!("lens match: {:?}", dev.lens_match.as_ref().map(|m| m.lens.clone()));

    let t1 = Instant::now();
    let (img, report) = dev.render(&settings, long_edge, true, None);
    println!("render {:.2}s -> {}x{}", t1.elapsed().as_secs_f32(), img.w, img.h);
    println!("RESULT {}", serde_json::json!({
        "describe": dev.describe(),
        "report": report.to_json(),
        "decode_s": (t0.elapsed().as_secs_f32() - t1.elapsed().as_secs_f32()),
        "render_s": t1.elapsed().as_secs_f32(),
        "width": img.w, "height": img.h,
    }));

    let t2 = Instant::now();
    // An output named .hdr.jpg, .hdr.png or .hdr.tif is developed for HDR.
    let wide = output::FORMATS.iter()
        .find(|f| f.hdr && out_path.ends_with(&format!(".hdr.{}", f.ext)));
    let png = match wide {
        Some(f) => {
            let hdr = dev.render_hdr(&settings, long_edge, true, None);
            println!("hdr {:.2}s", t2.elapsed().as_secs_f32());
            let base = lumiraw_core::hdr::base8(&img);
            lumiraw_core::hdr::save(hdr, Some(&base), f.id, 92, &dev.exif, None).expect("encode")
        }
        None => output::save(&img, "png8", 92, &dev.exif, None).expect("encode"),
    };
    std::fs::write(&out_path, &png).expect("write");
    println!("written {:.2}s, {} bytes -> {}", t2.elapsed().as_secs_f32(), png.len(), out_path);
    println!("total {:.2}s", t0.elapsed().as_secs_f32());
}
