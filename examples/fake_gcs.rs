//! A throwaway server with sample data, for trying the app without GCP:
//!
//!     cargo run --example fake_gcs
//!     STORAGE_EMULATOR_HOST=127.0.0.1:4443 BUCKET_GUI_CONFIG_DIR=target/demo cargo run
//!
//! Then open target/demo-setup.json in the app.

#[path = "../tests/support/fake_gcs.rs"]
#[allow(dead_code)]
mod fake_gcs;

use image::{ImageFormat, Rgb, RgbImage};
use serde_json::json;

fn picture(width: u32, height: u32, from: [u8; 3], to: [u8; 3], format: ImageFormat) -> Vec<u8> {
    let picture = RgbImage::from_fn(width, height, |x, y| {
        let t = (x + y) as f32 / (width + height) as f32;
        let mix = |i: usize| (f32::from(from[i]) * (1.0 - t) + f32::from(to[i]) * t) as u8;
        let (dx, dy) = (x.abs_diff(width * 3 / 4), y.abs_diff(height / 2));
        if dx * dx + dy * dy < (height / 4).pow(2) {
            Rgb([255, 244, 214])
        } else {
            Rgb([mix(0), mix(1), mix(2)])
        }
    });
    let mut out = std::io::Cursor::new(Vec::new());
    picture.write_to(&mut out, format).unwrap();
    out.into_inner()
}

#[tokio::main]
async fn main() {
    let fake = fake_gcs::Fake::default();
    let week = json!({"softDeletePolicy": {"retentionDurationSeconds": "604800"}});
    fake.bucket("demo-assets", week);
    fake.bucket("demo-documents", json!({"versioning": {"enabled": true}}));
    fake.bucket("demo-archive", json!({}));

    let b = "demo-assets";
    let sale = picture(1200, 630, [32, 74, 135], [240, 120, 80], ImageFormat::Jpeg);
    let hero = picture(1920, 800, [16, 92, 84], [230, 200, 90], ImageFormat::Jpeg);
    let logo = picture(400, 400, [60, 60, 70], [120, 130, 150], ImageFormat::Png);
    fake.put(b, "banner/sale-12-12.jpg", "image/jpeg", sale.clone());
    fake.put(b, "banner/hero.jpg", "image/jpeg", hero);
    fake.put(b, "banner/โปรโมชั่น ธันวาคม.jpg", "image/jpeg", sale.clone());
    fake.put(b, "category/logo.png", "image/png", logo.clone());
    fake.put(b, "campaign-cover.jpg", "image/jpeg", sale);
    fake.put(b, "logo.png", "image/png", logo);
    fake.put(b, "intro.mp4", "video/mp4", vec![0; 31_457_280]);
    fake.put(b, "terms.pdf", "application/pdf", vec![2; 204_800]);
    fake.put(
        b,
        "theme.json",
        "application/json",
        "{\n  \"accent\": \"#2457d6\"\n}\n",
    );
    fake.put(
        b,
        "ใบเสนอราคา ธันวาคม.pdf",
        "application/pdf",
        vec![2; 204_800],
    );
    fake.put("demo-documents", "readme.txt", "text/plain", "Hello\n");
    for i in 0..1300 {
        let name = format!("export-{i:05}.csv.gz");
        fake.put("demo-archive", &name, "application/gzip", "x");
    }
    for folder in ["invoices", "orders", "reports"] {
        fake.put(
            "demo-archive",
            &format!("{folder}/2026.csv"),
            "text/csv",
            "a,b\n",
        );
    }

    let setup = json!({"version": 1, "buckets": [
        {"bucket": b, "label": "Shop images", "cdn": "asset.example.com"},
        {"bucket": "demo-documents", "label": "Documents"},
        {"bucket": "demo-archive"},
    ]});
    std::fs::create_dir_all("target").unwrap();
    std::fs::write("target/demo-setup.json", setup.to_string()).unwrap();
    println!("serving on {}", fake.serve("127.0.0.1:4443").await);
    println!("setup file: target/demo-setup.json");
    std::future::pending::<()>().await;
}
