use core::sync::atomic::{AtomicU64, Ordering};
use img_parts::webp::WebP;
use img_parts::{jpeg::Jpeg, png::Png};
use img_parts::{ImageEXIF, ImageICC};
use log::{debug, error};
use rayon::prelude::*;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::{
    fs,
    path::{Path, PathBuf},
};
use walkdir::WalkDir;

pub mod config;
mod graphics;
pub mod rules;

pub use config::Config;
pub use graphics::{create_watermark_image, overlay_watermark};
pub use indicatif;
pub use rules::Rules;

use image::RgbaImage;
use indicatif::ProgressBar;

/// A file that could not be (fully) processed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Failure {
    /// Path relative to the input folder
    pub path: PathBuf,
    /// Error or panic message
    pub error: String,
    /// The watermarked image was written, only its metadata are missing.
    /// Otherwise the file is absent from the output folder.
    pub written: bool,
}

/// Apply recursively a watermark.
///
/// Input `folder` will be traversed, output data will be written in `target_dir`.
/// The watermark is customized through the `Config` struct.
/// The choice of which files/dirs are read or skipped is defined in `Rules` struct.
/// The progression is reported through a given `ProgressBar` struct.
///
/// The processing is multithreaded thanks to `rayon` crate
///
/// A file in error, even if a decoding library panics on it, doesn't stop
/// the processing of the others: it is part of the returned failures.
pub fn spread_watermark<P: AsRef<Path> + std::fmt::Debug + Sync>(
    folder: &P,
    target_dir: &P,
    cfg: &Config,
    rules: &Rules,
    progress: Option<&ProgressBar>,
) -> Result<Vec<Failure>, Box<dyn std::error::Error>> {
    if !folder.as_ref().is_dir() {
        return Err(Box::new(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("Path {folder:?} is not a directory as required"),
        )));
    }

    let watermark_img = create_watermark_image(cfg)?;

    let counter = AtomicU64::new(0);
    let entries = WalkDir::new(folder)
        .into_iter()
        .collect::<Result<Vec<walkdir::DirEntry>, walkdir::Error>>()?;
    let nb_entries = entries.len() as u64;
    if let Some(progress) = progress {
        progress.set_length(nb_entries);
    }

    // create directory structure first
    entries
        .par_iter()
        .filter(|entry| entry.path().is_dir())
        .for_each(|entry| {
            let path = entry.path();
            let relative_path = path.strip_prefix(folder).expect("can't strip prefix");
            let new_dir = target_dir.as_ref().join(relative_path);
            fs::create_dir_all(new_dir).expect("error creating dir");

            if progress.is_some() {
                counter.fetch_add(1, Ordering::Relaxed);
            }
        });

    if let Some(progress) = progress {
        let c = counter.fetch_add(1, Ordering::Relaxed);
        progress.set_position(c);
    }

    // handle files
    let mut failures = entries
        .into_par_iter()
        .filter(|entry| !entry.path().is_dir())
        .filter_map(|entry| {
            let path = entry.path();
            debug!("entry: {path:?}");

            let relative_path = path.strip_prefix(folder).expect("can't strip prefix");
            let target_path = target_dir.as_ref().join(relative_path);

            let failure = process_file(path, &target_path, &watermark_img, rules)
                .err()
                .map(|(error, written)| {
                    error!("Error processing {path:?} - {error}");
                    Failure {
                        path: relative_path.to_path_buf(),
                        error,
                        written,
                    }
                });

            // Progress update
            if let Some(progress) = progress {
                let c = counter.fetch_add(1, Ordering::Relaxed);
                if nb_entries < 1000 || c.is_multiple_of(100) {
                    progress.set_position(c);
                }
            }

            failure
        })
        .collect::<Vec<_>>();
    failures.sort_by(|a, b| a.path.cmp(&b.path));

    Ok(failures)
}

/// Watermark or copy a single file.
///
/// The error holds a message, and whether the target file is usable anyway.
fn process_file(
    path: &Path,
    target_path: &Path,
    watermark_img: &RgbaImage,
    rules: &Rules,
) -> Result<(), (String, bool)> {
    let written = catch_panic(|| {
        if rules.is_file_qualified(&path) {
            debug!("watermarking {path:?}");
            overlay_watermark(path, target_path, watermark_img)?;
            Ok(true)
        } else {
            debug!("copying {path:?}");
            fs::copy(path, target_path)?;
            Ok(false)
        }
    });

    match written {
        Ok(true) => catch_panic(|| recopy_metadata(path, target_path))
            .map_err(|e| (format!("metadata not recopied: {e}"), true)),
        Ok(false) => Ok(()),
        Err(e) => {
            // don't leave a truncated file behind
            fs::remove_file(target_path).ok();
            Err((e, false))
        }
    }
}

/// Run `f`, turning its error or its panic into a message.
fn catch_panic<T>(f: impl FnOnce() -> Result<T, Box<dyn std::error::Error>>) -> Result<T, String> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(result) => result.map_err(|e| e.to_string()),
        Err(panic) => Err(panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_else(|| "unknown panic".to_string())),
    }
}

// Recopy file's metadata from original file (`from`) to watermarked one (`to`)
fn recopy_metadata<P: AsRef<Path> + ?Sized + std::fmt::Debug>(
    from: &P,
    to: &P,
) -> Result<(), Box<dyn std::error::Error>> {
    let input = fs::read(from)?;
    let output = fs::read(to)?;

    let bytes = match from
        .as_ref()
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase()
        .as_str()
    {
        "png" => {
            let input_png = Png::from_bytes(input.into())?;
            let mut output_png = Png::from_bytes(output.into())?;
            output_png.set_exif(input_png.exif());
            output_png.set_icc_profile(input_png.icc_profile());
            output_png.encoder().bytes()
        }
        "jpg" | "jpeg" => {
            let input_jpg = Jpeg::from_bytes(input.into())?;
            let mut output_jpg = Jpeg::from_bytes(output.into())?;
            output_jpg.set_exif(input_jpg.exif());
            output_jpg.set_icc_profile(input_jpg.icc_profile());
            keep_metadata_position(&mut output_jpg);
            output_jpg.encoder().bytes()
        }
        "webp" => {
            let input_webp = WebP::from_bytes(input.into())?;
            let mut output_webp = WebP::from_bytes(output.into())?;
            output_webp.set_exif(input_webp.exif());
            output_webp.set_icc_profile(input_webp.icc_profile());
            output_webp.encoder().bytes()
        }
        other => {
            debug!("Extension ({other}) has no metadata to recopy: {from:?}");
            return Ok(());
        }
    };

    // the target is only touched once everything above succeeded
    fs::write(to, bytes)?;
    Ok(())
}

/// Puts metadata where img-parts 0.3 did: after the third segment, ICC profile first.
///
/// Files are compared by hash with the ones already online: metadata at another
/// place, even if identical, would mean uploading most of the website again.
fn keep_metadata_position(jpg: &mut Jpeg) {
    let segments = std::mem::take(jpg.segments_mut());
    let (icc, others): (Vec<_>, Vec<_>) = segments
        .into_iter()
        .partition(|s| s.contents().starts_with(b"ICC_PROFILE\0"));
    let (exif, mut others): (Vec<_>, Vec<_>) = others
        .into_iter()
        .partition(|s| s.contents().starts_with(b"Exif\0\0"));

    let position = others.len().min(3);
    others.splice(position..position, icc.into_iter().chain(exif));
    *jpg.segments_mut() = others;
}

#[cfg(test)]
mod tests {
    use super::{catch_panic, recopy_metadata, spread_watermark, Config, Rules};
    use image::GenericImageView;
    use img_parts::jpeg::Jpeg;
    use img_parts::webp::WebP;
    use img_parts::ImageEXIF;

    #[test]
    fn test_exif_read_maker_note() {
        let input = std::fs::read("data/exif/notes.jpg").unwrap();
        let jpg = Jpeg::from_bytes(input.into()).unwrap();
        let exif = jpg.exif().unwrap();
        assert!(exif.starts_with(b"II"));
        // println!("{exif:?}");
        let exif = exif.to_vec();
        let exif_contains = |note: &[u8]| exif.windows(note.len()).any(|window| window == note);
        assert!(exif_contains(b"COOLPIX P6000V1.0"));
        assert!(exif_contains(b"NIKON\0COOLPIX P6000"));
        assert!(exif_contains(b"Nikon Transfer 1.1 W\0:2008:11:01 21:15:08"));
    }

    #[test]
    fn test_exif_read_comments() {
        let input = std::fs::read("data/exif/comments.jpg").unwrap();
        let jpg = Jpeg::from_bytes(input.into()).unwrap();
        let exif = jpg.exif().unwrap();
        // comment added on Windows (Exif field `winxp-comments`)
        let comment = b"B\0A\0T\0A\0I\0L\0L\0O\0N\0 \0A\0I\0R\0 \x001\x002\0.\x001\x001\08\0 \0S\0E\0C\0T\0E\0U\0R\0 \0A\0I\0R\0 \x005\x001\0 \0C\0U\0I\0V\0R\0E\0 \0\xe0\0 \0p\0r\0i\0o\0r\0i\0 \0m\0a\0i\0s\0 \0n\0o\0n\0 \0d\0o\0r\0\xe9\0\0\0";
        assert!(exif.ends_with(comment));
    }

    #[test]
    fn test_exif_write_comments() {
        let input = "data/exif/comments.jpg";
        let work = "data/exif/test_output.jpg";
        std::fs::copy(input, work).unwrap();
        recopy_metadata(input, work).unwrap();

        let output_raw = std::fs::read(work).unwrap();
        let jpg = Jpeg::from_bytes(output_raw.into()).unwrap();
        let exif = jpg.exif().unwrap();
        // comment added on Windows (Exif field `winxp-comments`)
        let comment = b"B\0A\0T\0A\0I\0L\0L\0O\0N\0 \0A\0I\0R\0 \x001\x002\0.\x001\x001\08\0 \0S\0E\0C\0T\0E\0U\0R\0 \0A\0I\0R\0 \x005\x001\0 \0C\0U\0I\0V\0R\0E\0 \0\xe0\0 \0p\0r\0i\0o\0r\0i\0 \0m\0a\0i\0s\0 \0n\0o\0n\0 \0d\0o\0r\0\xe9\0\0\0";
        assert!(exif.ends_with(comment));
        std::fs::remove_file(work).unwrap();
    }

    #[test]
    fn test_exif_position() {
        let dir = std::env::temp_dir().join(format!("filigram-exif-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let work = dir.join("work.jpg");
        image::RgbImage::new(8, 8).save(&work).unwrap();
        recopy_metadata(std::path::Path::new("data/exif/comments.jpg"), &work).unwrap();

        let jpg = Jpeg::from_bytes(std::fs::read(&work).unwrap().into()).unwrap();
        let position = jpg
            .segments()
            .iter()
            .position(|s| s.contents().starts_with(b"Exif\0\0"));
        assert_eq!(position, Some(3));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// `image` saves WebP as lossless (VP8L): img-parts 0.3 panicked when adding Exif to it.
    #[test]
    fn test_exif_write_lossless_webp() {
        let input = "data/exif/test_lossless_input.webp";
        let work = "data/exif/test_lossless_output.webp";
        let img = image::RgbImage::from_pixel(64, 48, image::Rgb([200, 80, 30]));
        img.save(input).unwrap();
        img.save(work).unwrap();

        // source image carrying Exif, like the original files
        let jpg =
            Jpeg::from_bytes(std::fs::read("data/exif/comments.jpg").unwrap().into()).unwrap();
        let exif = jpg.exif().unwrap();
        let mut webp = WebP::from_bytes(std::fs::read(input).unwrap().into()).unwrap();
        webp.set_exif(Some(exif.clone()));
        webp.encoder()
            .write_to(std::fs::File::create(input).unwrap())
            .unwrap();

        recopy_metadata(input, work).unwrap();

        let output = WebP::from_bytes(std::fs::read(work).unwrap().into()).unwrap();
        assert_eq!(output.exif(), Some(exif));
        assert_eq!(output.dimensions(), Some((64, 48)));
        assert_eq!(image::open(work).unwrap().dimensions(), (64, 48));
        std::fs::remove_file(input).unwrap();
        std::fs::remove_file(work).unwrap();
    }

    #[test]
    fn test_failures_do_not_stop_processing() {
        let dir = std::env::temp_dir().join(format!("filigram-failures-{}", std::process::id()));
        let (input, output) = (dir.join("in"), dir.join("out"));
        std::fs::create_dir_all(input.join("sub")).unwrap();
        std::fs::create_dir_all(&output).unwrap();
        std::fs::copy("data/exif/comments.jpg", input.join("good.jpg")).unwrap();
        std::fs::write(input.join("notes.txt"), "hello").unwrap();
        std::fs::write(input.join("sub/broken.jpg"), "not a jpeg").unwrap();

        let rules = Rules {
            excluded_dirs: vec![],
            excluded_files: vec![],
            authorized_extensions: vec!["jpg".to_string()],
        };
        let failures = spread_watermark(&input, &output, &Config::default(), &rules, None).unwrap();

        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].path, std::path::Path::new("sub/broken.jpg"));
        assert!(!failures[0].written);
        assert!(output.join("good.jpg").exists());
        assert!(output.join("notes.txt").exists());
        assert!(!output.join("sub/broken.jpg").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_catch_panic() {
        let error = catch_panic(|| Ok("x".parse::<u8>().unwrap())).unwrap_err();
        assert!(error.contains("InvalidDigit"), "{error}");
        assert_eq!(
            catch_panic(|| Err::<(), _>("oops".into())).unwrap_err(),
            "oops"
        );
        assert_eq!(catch_panic(|| Ok(1)), Ok(1));
    }
}
