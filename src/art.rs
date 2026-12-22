use anyhow::{Context, Result, bail};
use pyo3::{
    prelude::*,
    types::{PyBytes, PyDict, PyDictMethods},
};
use serde_json::Value;

pub const SIZE: u32 = 1280;
const HALF: u32 = SIZE / 2;
const PALETTES: [([u8; 3], [u8; 3]); 8] = [
    ([64, 50, 34], [239, 183, 109]),
    ([60, 56, 41], [236, 218, 153]),
    ([64, 40, 33], [231, 128, 105]),
    ([64, 63, 44], [246, 236, 161]),
    ([65, 51, 44], [248, 189, 152]),
    ([48, 43, 67], [207, 176, 239]),
    ([37, 56, 67], [156, 219, 237]),
    ([67, 45, 57], [244, 170, 199]),
];

fn tile<'py>(py: Python<'py>, data: &[u8]) -> PyResult<Option<Bound<'py, PyAny>>> {
    let buf = py
        .import("io")?
        .call_method1("BytesIO", (PyBytes::new(py, data),))?;
    let src = py
        .import("PIL.Image")?
        .call_method1("open", (buf, "r", ("JPEG", "PNG", "WEBP")))?;
    let (w, h): (u64, u64) = src.getattr("size")?.extract()?;
    if w.saturating_mul(h) > 4096 * 4096 {
        return Ok(None);
    }
    let rgb = src.call_method1("convert", ("RGB",))?;
    py.import("PIL.ImageOps")?
        .call_method1("fit", (rgb, (HALF, HALF)))
        .map(Some)
}

pub fn render(art: &Value, photos: Vec<Option<Vec<u8>>>) -> Result<Vec<u8>> {
    // Non-personalized covers are the unmodified JPEGs from mix_art.py (Pillow 13).
    match art["kind"].as_str() {
        Some("daily") => return Ok(include_bytes!("art/daily.jpg").to_vec()),
        Some("discovery") => return Ok(include_bytes!("art/discovery.jpg").to_vec()),
        Some("new-release") => return Ok(include_bytes!("art/new-release.jpg").to_vec()),
        Some("mix") => (),
        _ => bail!("unknown cover art kind"),
    }
    let number = match art.get("number") {
        Some(n) => n.as_i64().context("expected integer mix number")?,
        None => 1,
    };
    let (bg, ink) = PALETTES[number.wrapping_sub(1).rem_euclid(8) as usize];
    Python::attach(|py| -> Result<Vec<u8>> {
        let bg = (bg[0], bg[1], bg[2]);
        let ink = (ink[0], ink[1], ink[2]);
        let image = py
            .import("PIL.Image")?
            .call_method1("new", ("RGB", (SIZE, SIZE), bg))?;
        let draw = py
            .import("PIL.ImageDraw")?
            .call_method1("Draw", (&image, "RGBA"))?;
        let diamond = |x: i32, y: i32, r: i32, alpha: u8| {
            draw.call_method1(
                "polygon",
                (
                    vec![(x, y - r), (x + r, y), (x, y + r), (x - r, y)],
                    (ink.0, ink.1, ink.2, alpha),
                ),
            )
        };
        for row in 0..7 {
            for col in 0..8 {
                if (row + col) % 2 == 0 && (4..=12).contains(&(row + col)) {
                    let alpha = if (row * 3 + col) % 7 == 0 { 255 } else { 50 };
                    diamond(8 + col * 128, 116 + row * 128, 24, alpha)?;
                }
            }
        }
        for (i, photo) in photos.into_iter().take(4).enumerate() {
            if let Some(tile) = photo
                .as_deref()
                .and_then(|data| tile(py, data).ok().flatten())
            {
                image.call_method1("paste", (tile, (i % 2 * 640, i / 2 * 640)))?;
            }
        }
        for y in 0..SIZE {
            let opacity = 78 + 146 * y.saturating_sub(790) / 490;
            draw.call_method1("line", ((0, y, SIZE - 1, y), (bg.0, bg.1, bg.2, opacity)))?;
        }

        let fonts = py.import("PIL.ImageFont")?;
        let font = fonts.call_method1("load_default", (144,))?;
        let opts = PyDict::new(py);
        opts.set_item("stroke_width", 4)?;
        draw.call_method(
            "text",
            ((88, 1144), "My Mix", ink, &font, "lm"),
            Some(&opts),
        )?;
        let x = 180
            + font
                .call_method1("getlength", ("My Mix",))?
                .extract::<f64>()?
                .round_ties_even() as i32;
        draw.call_method1("ellipse", ((x - 70, 1074, x + 70, 1214), ink))?;
        let badge = fonts.call_method1("load_default", (if number < 10 { 96 } else { 76 },))?;
        opts.set_item("stroke_width", 2)?;
        draw.call_method(
            "text",
            ((x, 1144), number.to_string(), bg, badge, "mm"),
            Some(&opts),
        )?;
        for (x, y) in [(1052, 116), (1108, 116), (1164, 116), (1108, 172)] {
            diamond(x, y, 26, 255)?;
        }
        let output = py.import("io")?.call_method0("BytesIO")?;
        let args = PyDict::new(py);
        args.set_item("quality", 90)?;
        image.call_method("save", (&output, "JPEG"), Some(&args))?;
        Ok(output.call_method0("getvalue")?.extract()?)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageFormat, Rgb, RgbImage};
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::io::Cursor;

    fn cover(art: Value, photos: Vec<Option<Vec<u8>>>) -> RgbImage {
        let bytes = render(&art, photos).unwrap();
        assert_eq!(image::guess_format(&bytes).unwrap(), ImageFormat::Jpeg);
        let image = image::load_from_memory(&bytes).unwrap().into_rgb8();
        assert_eq!(image.dimensions(), (1280, 1280));
        image
    }

    fn near(image: &RgbImage, x: u32, y: u32, expected: [u8; 3]) {
        let actual = image.get_pixel(x, y).0;
        assert!(
            actual.iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= 6),
            "at ({x}, {y}): {actual:?} != {expected:?}"
        );
    }

    #[test]
    fn static_covers() {
        for (kind, bg, ink) in [
            ("daily", [38, 55, 68], [163, 225, 244]),
            ("discovery", [53, 46, 42], [249, 214, 154]),
            ("new-release", [38, 65, 61], [183, 245, 198]),
        ] {
            let image = cover(json!({"kind":kind}), vec![]);
            near(&image, 0, 0, bg);
            near(&image, 1108, 116, ink);
        }
        assert!(render(&json!({"kind":"unknown"}), vec![]).is_err());
    }

    #[test]
    fn personalized_jpeg_matches_pillow() {
        let photo = RgbImage::from_pixel(80, 100, Rgb([255; 3]));
        let mut bytes = Cursor::new(Vec::new());
        photo.write_to(&mut bytes, ImageFormat::Png).unwrap();
        let data = render(
            &json!({"kind":"mix","number":4}),
            vec![Some(bytes.into_inner()), Some(b"invalid".to_vec()), None],
        )
        .unwrap();
        assert_eq!(
            format!("{:x}", Sha256::digest(data)),
            "628e4eb0b3aee16a6682a124ac9a41860ef6c25760108e5bdf6c0e546c2667d8"
        );
    }

    #[test]
    fn default_and_wrapped_mix() {
        let bytes = render(&json!({"kind":"mix"}), vec![]).unwrap();
        assert_eq!(
            format!("{:x}", Sha256::digest(bytes)),
            "cee0d24a1013811e9ef9ee0cab4fa31d7a094a6cc60bd659cf6d917ea2836de2"
        );
        let image = cover(json!({"kind":"mix"}), vec![]);
        near(&image, 320, 320, [64, 50, 34]);
        near(&image, 100, 1130, [239, 183, 109]);
        near(&image, 615, 1144, [239, 183, 109]);
        let image = cover(json!({"kind":"mix","number":12}), vec![]);
        near(&image, 320, 320, [64, 63, 44]);
        near(&image, 637, 1090, [246, 236, 161]);
        assert!(image.get_pixel(615, 1144)[0] < 90);
    }

    #[test]
    fn center_crop_missing_slots_and_gradient() {
        let mut photos = vec![None, Some(vec![1, 2, 3])];
        for format in [ImageFormat::Png, ImageFormat::WebP, ImageFormat::Jpeg] {
            let image = RgbImage::from_fn(48, 16, |x, _| {
                Rgb([if (16..32).contains(&x) { 255 } else { 0 }; 3])
            });
            let mut bytes = Cursor::new(Vec::new());
            image.write_to(&mut bytes, format).unwrap();
            let bytes = bytes.into_inner();
            if format == ImageFormat::Jpeg {
                Python::attach(|py| assert!(tile(py, &bytes).unwrap().is_some()));
            }
            photos.push(Some(bytes));
        }
        let image = cover(json!({"kind":"mix","number":4}), photos);
        near(&image, 320, 320, [64, 63, 44]);
        near(&image, 960, 320, [64, 63, 44]);
        near(&image, 32, 720, [197, 196, 190]);
        near(&image, 1248, 720, [197, 196, 190]);
        near(&image, 960, 1035, [142, 141, 130]);
    }
}
