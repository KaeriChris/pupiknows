//! Bilder neu kodieren (Profilbilder, Logo).
//!
//! Nur PNG, JPEG und WebP werden angenommen (am Inhalt erkannt, nicht am Namen).
//! Das Bild wird vollständig dekodiert, nach der EXIF-Ausrichtung gedreht,
//! verkleinert und als frisches PNG ausgegeben. Dabei fallen alle Metadaten weg
//! (EXIF mit GPS, Kommentare, Farbprofile) und eingeschleuste Daten im Original
//! können den Browser nie erreichen.

use std::io::Cursor;

use image::{
    DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits,
    codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder},
    imageops::FilterType,
};

/// Höchste Kantenlänge des Originals.
const MAX_SIDE: u32 = 8192;
/// Höchster Speicher für das Dekodieren.
const MAX_ALLOC: u64 = 300 * 1024 * 1024;

/// Vom Benutzer gewählter quadratischer Ausschnitt in Pixeln des (gedrehten) Originals.
/// `width` × `height` ist die Bildgröße, wie der Browser sie gesehen hat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Crop {
    /// Linke Kante.
    pub x: u32,
    /// Obere Kante.
    pub y: u32,
    /// Kantenlänge.
    pub size: u32,
    /// Bildbreite laut Browser.
    pub width: u32,
    /// Bildhöhe laut Browser.
    pub height: u32,
}

/// Kleinster Ausschnitt; kleinere werden vergrößert.
const MIN_CROP: u32 = 16;

/// Fehlertext, wenn der Ausschnitt nicht zum Bild passt (eigener Exit-Code).
pub const BAD_CROP: &str = "Ausschnitt passt nicht zum Bild";

impl Crop {
    /// Liest `x y size width height` aus Aufruf-Argumenten. Nur Dezimalzahlen.
    pub fn parse(args: &[String]) -> Option<Self> {
        let [x, y, size, width, height] = args else {
            return None;
        };
        let num = |s: &String| -> Option<u32> {
            (!s.is_empty() && s.len() <= 5 && s.bytes().all(|b| b.is_ascii_digit()))
                .then(|| s.parse().ok())
                .flatten()
        };
        Some(Self {
            x: num(x)?,
            y: num(y)?,
            size: num(size)?,
            width: num(width)?,
            height: num(height)?,
        })
    }

    /// Passt den Ausschnitt in das Bild ein (Rundungsfehler aus dem Browser) und
    /// liefert `(x, y, size)`. Abgelehnt wird, wenn der Browser das Bild anders
    /// gesehen hat (z. B. Drehung nicht beachtet) oder der Ausschnitt daneben liegt.
    fn fit(self, width: u32, height: u32) -> Result<(u32, u32, u32), String> {
        if (self.width, self.height) != (width, height) || self.x >= width || self.y >= height {
            return Err(BAD_CROP.into());
        }
        let size = self.size.max(MIN_CROP).min(width).min(height);
        Ok((self.x.min(width - size), self.y.min(height - size), size))
    }
}

/// Zielform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// Quadratisch, 256 × 256: gewählter Ausschnitt oder die Mitte.
    Avatar(Option<Crop>),
    /// Seitenverhältnis bleibt, höchstens `n` × `n` Pixel; kleinere bleiben, wie
    /// sie sind (Logo: 512, Vorschaubilder: siehe [`Shape::preview`]).
    Fit(u32),
}

/// Kleinste und größte Kantenlänge für Vorschaubilder.
const PREVIEW_SIDES: std::ops::RangeInclusive<u32> = 32..=2048;

impl Shape {
    /// Liest die Kantenlänge eines Vorschaubilds aus einem Aufruf-Argument.
    pub fn preview(arg: &str) -> Option<Self> {
        if arg.is_empty() || arg.len() > 4 || !arg.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let n: u32 = arg.parse().ok()?;
        PREVIEW_SIDES.contains(&n).then_some(Self::Fit(n))
    }
}

/// Dekodiert, normalisiert und kodiert ein Bild neu.
pub fn reencode(input: &[u8], shape: Shape) -> Result<Vec<u8>, String> {
    let format = image::guess_format(input).map_err(|_| "kein Bild".to_owned())?;
    if !matches!(
        format,
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP
    ) {
        return Err("nur PNG, JPEG und WebP".into());
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(MAX_ALLOC);
    let mut reader = ImageReader::with_format(Cursor::new(input), format);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(|e| e.to_string())?;
    let orientation = decoder.orientation().map_err(|e| e.to_string())?;
    let mut img = DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
    img.apply_orientation(orientation);
    let img = match shape {
        Shape::Avatar(None) => img.resize_to_fill(256, 256, FilterType::Lanczos3),
        Shape::Avatar(Some(c)) => {
            let (x, y, size) = c.fit(img.width(), img.height())?;
            img.crop_imm(x, y, size, size)
                .resize_exact(256, 256, FilterType::Lanczos3)
        }
        Shape::Fit(n) if img.width() > n || img.height() > n => {
            img.resize(n, n, FilterType::Lanczos3)
        }
        Shape::Fit(_) => img,
    };
    // Große Vorschaubilder: schneller kodieren, die Größe zählt hier weniger.
    let compression = match shape {
        Shape::Fit(n) if n > 512 => CompressionType::Default,
        _ => CompressionType::Best,
    };
    let rgba = DynamicImage::ImageRgba8(img.into_rgba8());
    let mut out = Vec::new();
    rgba.write_with_encoder(PngEncoder::new_with_quality(
        &mut out,
        compression,
        PngFilter::Adaptive,
    ))
    .map_err(|e| e.to_string())?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use image::{ImageEncoder, Rgba, RgbaImage, codecs::jpeg::JpegEncoder};

    use super::*;

    fn png(w: u32, h: u32) -> Vec<u8> {
        let img = RgbaImage::from_pixel(w, h, Rgba([10, 120, 50, 255]));
        let mut out = Vec::new();
        PngEncoder::new(&mut out)
            .write_image(&img, w, h, image::ExtendedColorType::Rgba8)
            .unwrap();
        out
    }

    #[test]
    fn avatar_is_square_png() {
        let out = reencode(&png(800, 300), Shape::Avatar(None)).unwrap();
        let img = image::load_from_memory_with_format(&out, ImageFormat::Png).unwrap();
        assert_eq!((img.width(), img.height()), (256, 256));
    }

    #[test]
    fn manual_crop_takes_chosen_area() {
        // Links grün, rechts weiß; Ausschnitt rechts muss weiß sein.
        let mut img = RgbaImage::from_pixel(400, 200, Rgba([10, 120, 50, 255]));
        for x in 200..400 {
            for y in 0..200 {
                img.put_pixel(x, y, Rgba([255, 255, 255, 255]));
            }
        }
        let mut src = Vec::new();
        PngEncoder::new(&mut src)
            .write_image(&img, 400, 200, image::ExtendedColorType::Rgba8)
            .unwrap();
        let crop = Crop {
            x: 220,
            y: 10,
            size: 150,
            width: 400,
            height: 200,
        };
        let out = reencode(&src, Shape::Avatar(Some(crop))).unwrap();
        let o = image::load_from_memory(&out).unwrap().into_rgba8();
        assert_eq!(o.dimensions(), (256, 256));
        assert_eq!(o.get_pixel(128, 128).0, [255, 255, 255, 255]);
        let c = |x, y, size, width, height| {
            Shape::Avatar(Some(Crop {
                x,
                y,
                size,
                width,
                height,
            }))
        };
        // Zu groß oder winzig wird eingepasst.
        assert!(reencode(&src, c(390, 0, 5000, 400, 200)).is_ok());
        assert!(reencode(&src, c(0, 0, 1, 400, 200)).is_ok());
        // Daneben oder anders gedreht gesehen: abgelehnt.
        let off = reencode(&src, c(400, 0, 50, 400, 200)).unwrap_err();
        assert_eq!(off, BAD_CROP);
        let turned = reencode(&src, c(0, 0, 50, 200, 400)).unwrap_err();
        assert_eq!(turned, BAD_CROP);
    }

    #[test]
    fn crop_args_are_strict() {
        let a = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            Crop::parse(&a(&["1", "2", "300", "640", "480"])),
            Some(Crop {
                x: 1,
                y: 2,
                size: 300,
                width: 640,
                height: 480,
            })
        );
        assert!(Crop::parse(&a(&["1", "2", "3"])).is_none());
        assert!(Crop::parse(&a(&["-1", "2", "3", "4", "5"])).is_none());
        assert!(Crop::parse(&a(&["1", "2", "999999", "4", "5"])).is_none());
        assert!(Crop::parse(&a(&["1", "2", "3", "4", "5", "6"])).is_none());
        assert!(Crop::parse(&a(&["1", "+2", "3", "4", "5"])).is_none());
    }

    #[test]
    fn preview_sizes_are_strict() {
        assert_eq!(Shape::preview("320"), Some(Shape::Fit(320)));
        assert_eq!(Shape::preview("2048"), Some(Shape::Fit(2048)));
        for bad in ["", "31", "2049", "+320", "0320x", "99999"] {
            assert_eq!(Shape::preview(bad), None, "{bad}");
        }
        let out = reencode(&png(3000, 1000), Shape::Fit(1600)).unwrap();
        let img = image::load_from_memory(&out).unwrap();
        assert_eq!((img.width(), img.height()), (1600, 533));
    }

    #[test]
    fn logo_keeps_ratio_and_small_stays() {
        let out = reencode(&png(1024, 256), Shape::Fit(512)).unwrap();
        let img = image::load_from_memory(&out).unwrap();
        assert_eq!((img.width(), img.height()), (512, 128));
        let out = reencode(&png(40, 20), Shape::Fit(512)).unwrap();
        let img = image::load_from_memory(&out).unwrap();
        assert_eq!((img.width(), img.height()), (40, 20));
    }

    #[test]
    fn jpeg_accepted_and_metadata_gone() {
        let img = image::RgbImage::from_pixel(64, 64, image::Rgb([200, 10, 10]));
        let mut jpg = Vec::new();
        JpegEncoder::new(&mut jpg)
            .write_image(&img, 64, 64, image::ExtendedColorType::Rgb8)
            .unwrap();
        // Kommentar-Segment mit „GEHEIM“ direkt nach SOI einfügen.
        let mut with_meta = jpg[..2].to_vec();
        let text = b"GEHEIM-GPS";
        with_meta.extend_from_slice(&[0xFF, 0xFE, 0, (text.len() + 2) as u8]);
        with_meta.extend_from_slice(text);
        with_meta.extend_from_slice(&jpg[2..]);
        let out = reencode(&with_meta, Shape::Avatar(None)).unwrap();
        assert!(out.starts_with(b"\x89PNG"));
        assert!(!out.windows(text.len()).any(|w| w == text));
    }

    #[test]
    fn rejects_other_formats_and_garbage() {
        assert!(reencode(b"GIF89a....", Shape::Avatar(None)).is_err());
        assert!(
            reencode(
                b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>",
                Shape::Fit(512)
            )
            .is_err()
        );
        assert!(reencode(&png(10, 10)[..30], Shape::Avatar(None)).is_err());
    }

    #[test]
    fn rejects_huge_dimensions() {
        // Kopfzeile behauptet 20000 × 20000: muss vor dem Speicherholen scheitern.
        let mut p = png(1, 1);
        p[16..20].copy_from_slice(&20000u32.to_be_bytes());
        p[20..24].copy_from_slice(&20000u32.to_be_bytes());
        assert!(reencode(&p, Shape::Avatar(None)).is_err());
    }
}
