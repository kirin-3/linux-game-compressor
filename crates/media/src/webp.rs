use crate::pixels::{can_share, parse_pam, Pixels};
use compressor_core::{
    process::{run_process, run_process_with, ProcessIo, ProcessOutput},
    registry::{Conversion, ConvertError, Operation, Transformer},
    ConvertSettings, ImageSettings, MediaKind, ToolSpec,
};
use std::{
    ffi::{OsStr, OsString},
    io,
    path::Path,
    process::Command,
};
use tokio_util::sync::CancellationToken;

pub struct WebpTransformer;
impl WebpTransformer {
    pub fn arguments(
        source: &Path,
        output: &Path,
        settings: &ImageSettings,
    ) -> io::Result<Vec<OsString>> {
        if !source.is_absolute() || !output.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "encoder paths must be absolute",
            ));
        }
        let mut args = Self::options(settings);
        args.extend([
            source.as_os_str().to_owned(),
            "-o".into(),
            output.as_os_str().to_owned(),
        ]);
        Ok(args)
    }
    fn options(settings: &ImageSettings) -> Vec<OsString> {
        let mut args: Vec<OsString> = vec![
            "-quiet".into(),
            "-metadata".into(),
            "none".into(),
            "-q".into(),
            if settings.lossless {
                "100".into()
            } else {
                settings.quality.to_string().into()
            },
            "-m".into(),
            settings.effort.to_string().into(),
            "-alpha_q".into(),
            "100".into(),
        ];
        if settings.lossless {
            args.push("-lossless".into());
        }
        if settings.sharp_yuv && !settings.lossless {
            args.push("-sharp_yuv".into());
        }
        args
    }
    /// Encode pixels that were already decoded, saving cwebp from doing it again.
    async fn encode_pixels(
        pixels: &Pixels,
        output: &Path,
        settings: &ImageSettings,
        cancel: &CancellationToken,
        force: &CancellationToken,
    ) -> io::Result<()> {
        let mut args = Self::options(settings);
        args.extend(["-o".into(), output.as_os_str().to_owned()]);
        args.extend(["--".into(), "-".into()]);
        let streams = ProcessIo {
            input: Some(pixels.pam()),
            capture_stdout: false,
        };
        let result = run_process_with("cwebp".as_ref(), args, streams, cancel, force).await?;
        Self::check_encoder(&result)
    }
    async fn encode_file(
        source: &Path,
        output: &Path,
        settings: &ImageSettings,
        cancel: &CancellationToken,
        force: &CancellationToken,
    ) -> io::Result<()> {
        let args = Self::arguments(source, output, settings)?;
        let result = run_process("cwebp".as_ref(), args, cancel, force).await?;
        Self::check_encoder(&result)
    }
    fn check_encoder(result: &ProcessOutput) -> io::Result<()> {
        if result.cancelled {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        if !result.status.success() {
            return Err(io::Error::other(format!(
                "cwebp: {}",
                String::from_utf8_lossy(&result.stderr)
            )));
        }
        Ok(())
    }
    /// Decode a WebP with dwebp into a PAM file in memory.
    async fn decode_webp(
        path: &Path,
        cancel: &CancellationToken,
        force: &CancellationToken,
    ) -> io::Result<Vec<u8>> {
        let args: [&OsStr; 5] = [
            "-quiet".as_ref(),
            "-pam".as_ref(),
            path.as_os_str(),
            "-o".as_ref(),
            "-".as_ref(),
        ];
        let streams = ProcessIo {
            input: None,
            capture_stdout: true,
        };
        let result = run_process_with("dwebp".as_ref(), args, streams, cancel, force).await?;
        check_decoder(&result)?;
        Ok(result.stdout)
    }
    /// The source's pixels, if encoding them gives the same result as encoding
    /// the file and they are not too large to keep in memory meanwhile.
    async fn pixels_for_encoder(
        source: &Path,
        settings: &ImageSettings,
        cancel: &CancellationToken,
        force: &CancellationToken,
    ) -> Option<Pixels> {
        // Otherwise cwebp decodes a WebP straight to YUV, and going through RGB
        // would cost some quality.
        let webp_as_rgb = settings.lossless || settings.sharp_yuv;
        let path = source.to_owned();
        let (webp, pixels) = tokio::task::spawn_blocking(move || {
            let format = crate::detect(&path).ok()?;
            if !can_share(&path) {
                return None;
            }
            match format {
                crate::ImageFormat::Png => Some((false, Pixels::read_png_for_encoder(&path))),
                crate::ImageFormat::Webp if webp_as_rgb => Some((true, None)),
                _ => None,
            }
        })
        .await
        .ok()??;
        if webp {
            let pam = Self::decode_webp(source, cancel, force).await.ok()?;
            return Pixels::from_pam(pam).ok();
        }
        pixels
    }
    /// Decode `output` with dwebp and compare it with the source's pixels.
    async fn check_output(
        source: Pixels,
        output: &Path,
        lossless: bool,
        cancel: &CancellationToken,
        force: &CancellationToken,
    ) -> io::Result<()> {
        let decoded = Self::decode_webp(output, cancel, force).await?;
        let output = output.to_owned();
        tokio::task::spawn_blocking(move || validate_decoded(&source, &output, &decoded, lossless))
            .await
            .map_err(io::Error::other)?
    }
    /// Decode a WebP fully, for verifying an already validated output by hash.
    pub async fn validate_output(output: &Path, cancel: &CancellationToken) -> io::Result<()> {
        // Without -o, dwebp decodes the image and writes nothing.
        let args: [&OsStr; 2] = ["-quiet".as_ref(), output.as_os_str()];
        let result = run_process("dwebp".as_ref(), args, cancel, &CancellationToken::new()).await?;
        check_decoder(&result)
    }
    pub fn version() -> io::Result<String> {
        let output = Command::new("cwebp")
            .arg("-version")
            .stdin(std::process::Stdio::null())
            .output()?;
        if !output.status.success() {
            return Err(io::Error::other("cwebp -version failed"));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }
}
impl Transformer for WebpTransformer {
    fn kind(&self) -> MediaKind {
        MediaKind::Image
    }
    fn required_tools(&self) -> Vec<ToolSpec> {
        ["cwebp", "dwebp"]
            .into_iter()
            .map(|name| ToolSpec {
                name: name.into(),
                package: "libwebp-utils".into(),
                features: vec![],
            })
            .collect()
    }
    fn transform<'a>(
        &'a self,
        source: &'a Path,
        output: &'a Path,
        settings: &'a ConvertSettings,
        cancel: &'a CancellationToken,
    ) -> Operation<'a, Option<String>> {
        Box::pin(async move {
            let force = CancellationToken::new();
            self.transform_with_force(source, output, settings, cancel, &force)
                .await
        })
    }
    fn transform_with_force<'a>(
        &'a self,
        source: &'a Path,
        output: &'a Path,
        settings: &'a ConvertSettings,
        cancel: &'a CancellationToken,
        force: &'a CancellationToken,
    ) -> Operation<'a, Option<String>> {
        Box::pin(async move {
            let ConvertSettings::Image(image) = settings else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "expected image settings",
                ));
            };
            Self::encode_file(source, output, image, cancel, force).await?;
            Ok(Some("metadata dropped".into()))
        })
    }
    fn validate<'a>(
        &'a self,
        source: &'a Path,
        output: &'a Path,
        settings: &'a ConvertSettings,
        cancel: &'a CancellationToken,
    ) -> Operation<'a, ()> {
        Box::pin(async move {
            let force = CancellationToken::new();
            self.validate_with_force(source, output, settings, cancel, &force)
                .await
        })
    }
    fn validate_with_force<'a>(
        &'a self,
        source: &'a Path,
        output: &'a Path,
        settings: &'a ConvertSettings,
        cancel: &'a CancellationToken,
        force: &'a CancellationToken,
    ) -> Operation<'a, ()> {
        Box::pin(async move {
            let ConvertSettings::Image(image) = settings else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "expected image settings",
                ));
            };
            let source = source.to_owned();
            let source = tokio::task::spawn_blocking(move || Pixels::read(&source))
                .await
                .map_err(io::Error::other)??;
            Self::check_output(source, output, image.lossless, cancel, force).await
        })
    }
    fn convert<'a>(
        &'a self,
        source: &'a Path,
        output: &'a Path,
        settings: &'a ConvertSettings,
        cancel: &'a CancellationToken,
        force: &'a CancellationToken,
    ) -> Conversion<'a> {
        Box::pin(async move {
            let ConvertSettings::Image(image) = settings else {
                return Err(ConvertError::Encoder(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "expected image settings",
                )));
            };
            // Decode the source once, for both the encoder and the check.
            let pixels = Self::pixels_for_encoder(source, image, cancel, force).await;
            if let Some(pixels) = pixels {
                if Self::encode_pixels(&pixels, output, image, cancel, force)
                    .await
                    .is_ok()
                {
                    Self::check_output(pixels, output, image.lossless, cancel, force)
                        .await
                        .map_err(ConvertError::Validation)?;
                    return Ok(Some("metadata dropped".into()));
                }
            }
            let note = self
                .transform_with_force(source, output, settings, cancel, force)
                .await
                .map_err(ConvertError::Encoder)?;
            tokio::fs::metadata(output)
                .await
                .map_err(ConvertError::NoOutput)?;
            self.validate_with_force(source, output, settings, cancel, force)
                .await
                .map_err(ConvertError::Validation)?;
            Ok(note)
        })
    }
}

fn check_decoder(result: &ProcessOutput) -> io::Result<()> {
    if result.cancelled {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
    }
    if !result.status.success() {
        return Err(io::Error::other(format!(
            "decode failed: {}",
            String::from_utf8_lossy(&result.stderr)
        )));
    }
    Ok(())
}

fn validate_decoded(
    source: &Pixels,
    output: &Path,
    decoded: &[u8],
    lossless: bool,
) -> io::Result<()> {
    let decoded = parse_pam(decoded)?;
    if decoded.width != source.width() || decoded.height != source.height() {
        return Err(io::Error::other("dimensions changed"));
    }
    if lossless && !source.same_visible_pixels(&decoded) {
        return Err(io::Error::other("pixels changed"));
    }
    if source.has_transparency() {
        if !webp_has_alpha(output)? {
            return Err(io::Error::other("alpha channel lost"));
        }
        if !source.keeps_transparent_pixels(&decoded) {
            return Err(io::Error::other("transparent pixels changed"));
        }
    }
    Ok(())
}

fn webp_has_alpha(path: &Path) -> io::Result<bool> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path)?;
    let mut riff = [0u8; 12];
    f.read_exact(&mut riff)?;
    if &riff[..4] != b"RIFF" || &riff[8..] != b"WEBP" {
        return Err(io::Error::other("decode failed: invalid WebP"));
    }
    loop {
        let mut chunk = [0u8; 8];
        match f.read_exact(&mut chunk) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        }
        let len = u32::from_le_bytes(chunk[4..].try_into().unwrap());
        match &chunk[..4] {
            b"VP8X" if len >= 1 => {
                let mut flags = [0];
                f.read_exact(&mut flags)?;
                if flags[0] & 0x10 != 0 {
                    return Ok(true);
                }
                f.seek(SeekFrom::Current(i64::from(len - 1) + i64::from(len % 2)))?;
            }
            b"ALPH" => return Ok(true),
            b"VP8L" if len >= 5 => {
                let mut header = [0; 5];
                f.read_exact(&mut header)?;
                if header[0] != 0x2f {
                    return Err(io::Error::other("decode failed: invalid VP8L"));
                }
                return Ok(header[4] & 0x10 != 0);
            }
            _ => {
                f.seek(SeekFrom::Current(i64::from(len) + i64::from(len % 2)))?;
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn arguments_follow_profile_and_are_absolute() {
        let p = ImageSettings {
            quality: 90,
            effort: 6,
            sharp_yuv: true,
            reencode_webp: false,
            lossless: false,
        };
        let args =
            WebpTransformer::arguments(Path::new("/game/-a.png"), Path::new("/tmp/out.webp"), &p)
                .unwrap();
        assert_eq!(
            args,
            [
                "-quiet",
                "-metadata",
                "none",
                "-q",
                "90",
                "-m",
                "6",
                "-alpha_q",
                "100",
                "-sharp_yuv",
                "/game/-a.png",
                "-o",
                "/tmp/out.webp"
            ]
            .iter()
            .map(OsString::from)
            .collect::<Vec<_>>()
        );
        assert!(
            WebpTransformer::arguments(Path::new("relative"), Path::new("/tmp/out.webp"), &p)
                .is_err()
        );
    }
    #[tokio::test]
    async fn lossless_checks_visible_pixels_and_legacy_settings() -> io::Result<()> {
        let fixture = compressor_test_fixtures::Fixture::new()?;
        let source = fixture.root().join("game/images/sprite transparent.png");
        let dir = tempfile::tempdir()?;
        let output = dir.path().join("out.webp");
        let mut image_settings = compressor_core::ResolvedSettings::default().image();
        let legacy = serde_json::to_value(&image_settings)?;
        let mut legacy = legacy.as_object().unwrap().clone();
        legacy.remove("lossless");
        assert!(!serde_json::from_value::<ImageSettings>(legacy.into())?.lossless);
        image_settings.lossless = true;
        let settings = ConvertSettings::Image(image_settings);
        let token = CancellationToken::new();
        WebpTransformer
            .transform(&source, &output, &settings, &token)
            .await?;
        WebpTransformer
            .validate(&source, &output, &settings, &token)
            .await?;
        let mut altered = image::open(&source).map_err(io::Error::other)?.into_rgba8();
        let pixel = altered.pixels_mut().find(|p| p[3] != 0).unwrap();
        pixel[0] ^= 1;
        let changed = dir.path().join("changed.png");
        altered.save(&changed).map_err(io::Error::other)?;
        WebpTransformer
            .transform(&changed, &output, &settings, &token)
            .await?;
        assert!(WebpTransformer
            .validate(&source, &output, &settings, &token)
            .await
            .unwrap_err()
            .to_string()
            .contains("pixels changed"));
        Ok(())
    }
    #[tokio::test]
    async fn validator_checks_dimensions_decode_and_transparency() -> io::Result<()> {
        let fixture = compressor_test_fixtures::Fixture::new()?;
        let images = fixture.root().join("game/images");
        let dir = tempfile::tempdir()?;
        let output = dir.path().join("encoded.webp");
        let token = CancellationToken::new();
        let p = ConvertSettings::Image(compressor_core::ResolvedSettings::default().image());
        let codec = WebpTransformer;
        let transparent = images.join("sprite transparent.png");
        codec.transform(&transparent, &output, &p, &token).await?;
        codec.validate(&transparent, &output, &p, &token).await?;
        codec
            .transform(&images.join("rgba-opaque.png"), &output, &p, &token)
            .await?;
        codec
            .validate(&images.join("rgba-opaque.png"), &output, &p, &token)
            .await?;
        assert!(codec
            .validate(&transparent, &output, &p, &token)
            .await
            .unwrap_err()
            .to_string()
            .contains("alpha"));
        let different = dir.path().join("different.png");
        image::RgbaImage::new(3, 4)
            .save(&different)
            .map_err(io::Error::other)?;
        codec.transform(&different, &output, &p, &token).await?;
        assert!(codec
            .validate(&transparent, &output, &p, &token)
            .await
            .unwrap_err()
            .to_string()
            .contains("dimensions changed"));
        std::fs::write(&output, b"RIFFtruncated")?;
        assert!(codec
            .validate(&transparent, &output, &p, &token)
            .await
            .unwrap_err()
            .to_string()
            .contains("decode failed"));
        Ok(())
    }

    /// `png` with a gAMA chunk after its header.
    fn with_gamma(png: &[u8], gamma: u32) -> Vec<u8> {
        let mut chunk = b"gAMA".to_vec();
        chunk.extend(gamma.to_be_bytes());
        let crc = !chunk.iter().fold(u32::MAX, |crc, byte| {
            (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
                (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg())
            })
        });
        let mut out = png[..33].to_vec();
        out.extend(4u32.to_be_bytes());
        out.extend(chunk);
        out.extend(crc.to_be_bytes());
        out.extend(&png[33..]);
        out
    }

    #[tokio::test]
    async fn shared_pixels_encode_to_the_same_file() -> io::Result<()> {
        use image::{DynamicImage, ImageBuffer};
        let dir = tempfile::tempdir()?;
        let rgba = image::RgbaImage::from_fn(90, 70, |x, y| {
            let alpha = if x < 20 { 0 } else { (y * 3) as u8 };
            image::Rgba([(x * 2) as u8, (y * 3) as u8, (x * y) as u8, alpha])
        });
        let rgba = DynamicImage::from(rgba);
        let wide = ImageBuffer::from_fn(40, 30, |x, y| {
            image::Rgb([(x * 1601) as u16, (y * 2003) as u16, (x * y * 50) as u16])
        });
        let png = |image: &DynamicImage| {
            let mut out = io::Cursor::new(Vec::new());
            image
                .write_to(&mut out, image::ImageFormat::Png)
                .map_err(io::Error::other)?;
            Ok::<_, io::Error>(out.into_inner())
        };
        let rgb = png(&rgba.to_rgb8().into())?;
        let webp = |lossless: bool| {
            let path = dir.path().join("source.webp");
            let mut command = Command::new("cwebp");
            command.args(["-quiet", if lossless { "-lossless" } else { "-noalpha" }]);
            let input = dir.path().join("source.png");
            std::fs::write(&input, png(&rgba)?)?;
            let status = command.arg(&input).arg("-o").arg(&path).status()?;
            assert!(status.success());
            std::fs::read(path)
        };
        // Each source, and whether its pixels can be shared with the encoder.
        let sources = [
            ("rgba", png(&rgba)?, true),
            ("rgb", rgb.clone(), true),
            ("gray", png(&rgba.to_luma8().into())?, true),
            ("gray-alpha", png(&rgba.to_luma_alpha8().into())?, true),
            ("standard-gamma", with_gamma(&rgb, 45_455), true),
            ("linear-gamma", with_gamma(&rgb, 100_000), false),
            ("sixteen-bit", png(&DynamicImage::ImageRgb16(wide))?, false),
            ("lossless-webp", webp(true)?, false),
            ("lossy-webp", webp(false)?, false),
        ];
        let default = compressor_core::ResolvedSettings::default().image();
        let sharp = ImageSettings {
            sharp_yuv: true,
            ..default.clone()
        };
        let lossless = ImageSettings {
            lossless: true,
            ..default.clone()
        };
        let token = CancellationToken::new();
        let mut encoded = Vec::new();
        for image in [default, sharp, lossless] {
            let rgb_only = image.sharp_yuv || image.lossless;
            let settings = ConvertSettings::Image(image.clone());
            for (name, data, shared) in &sources {
                // The lossless check refuses these, because cwebp reads them
                // differently from the decoder here.
                if image.lossless && ["linear-gamma", "sixteen-bit"].contains(name) {
                    continue;
                }
                let source = dir.path().join(name);
                std::fs::write(&source, data)?;
                let pixels =
                    WebpTransformer::pixels_for_encoder(&source, &image, &token, &token).await;
                // cwebp reads a WebP as RGB only for these settings.
                let shared = *shared || (rgb_only && name.ends_with("webp"));
                assert_eq!(pixels.is_some(), shared, "{name} {image:?}");
                let [alone, together] = ["alone", "together"].map(|n| dir.path().join(n));
                WebpTransformer
                    .transform(&source, &alone, &settings, &token)
                    .await?;
                WebpTransformer
                    .convert(&source, &together, &settings, &token, &token)
                    .await
                    .map_err(io::Error::other)?;
                encoded.push(std::fs::read(&together)?);
                assert!(
                    std::fs::read(alone)? == encoded[encoded.len() - 1],
                    "{name} {image:?}"
                );
            }
        }
        assert_eq!(encoded[1], encoded[4]);
        // Without the exception for gamma, this file would lose its correction.
        assert_ne!(encoded[1], encoded[5]);
        Ok(())
    }

    #[tokio::test]
    async fn small_profile_validates_still_webp_and_keeps_larger_result() -> io::Result<()> {
        use compressor_core::{
            registry::TransformerRegistry, Action, EngineInfo, Entry, Plan, StoredPath,
        };
        use std::sync::Arc;
        let fixture = compressor_test_fixtures::Fixture::new()?;
        let dir = tempfile::tempdir()?;
        let source_dir = dir.path().join("input");
        std::fs::create_dir(&source_dir)?;
        let source = source_dir.join("sprite.png");
        let status = Command::new("cwebp")
            .args(["-quiet", "-lossless", "-z", "9"])
            .arg(fixture.root().join("game/images/sprite transparent.png"))
            .arg("-o")
            .arg(&source)
            .status()?;
        assert!(status.success());
        let resolved = compressor_core::settings::resolve(
            Some("small"),
            &[],
            "test",
            &std::collections::BTreeMap::from([("test".into(), vec![])]),
        )?;
        let profile = ConvertSettings::Image(resolved.image());
        let converted = dir.path().join("check.webp");
        let token = CancellationToken::new();
        WebpTransformer
            .transform(&source, &converted, &profile, &token)
            .await?;
        WebpTransformer
            .validate(&source, &converted, &profile, &token)
            .await?;
        assert!(webp_has_alpha(&converted)?);
        let opaque = dir.path().join("opaque.webp");
        WebpTransformer
            .transform(
                &fixture.root().join("game/images/rgba-opaque.png"),
                &opaque,
                &profile,
                &token,
            )
            .await?;
        assert!(WebpTransformer
            .validate(&source, &opaque, &profile, &token)
            .await
            .unwrap_err()
            .to_string()
            .contains("alpha"));
        assert!(std::fs::metadata(&converted)?.len() >= std::fs::metadata(&source)?.len());
        let (size, hash) = compressor_core::planning::hash_input(&source)?;
        let plan = Plan {
            plan_version: 6,
            input_root: StoredPath(source_dir.canonicalize()?),
            engine: EngineInfo {
                name: "fake".into(),
                version: None,
                excluded_paths: vec![],
                notes: vec![],
                version_check_overridden: false,
            },
            settings: resolved,
            tools: WebpTransformer.required_tools(),
            entries: vec![Entry {
                path: StoredPath("sprite.png".into()),
                member: None,
                size,
                hash,
                action: Action::Convert {
                    kind: MediaKind::Image,
                    target: "webp".into(),
                    encoder: "cwebp".into(),
                    envelope: None,
                    settings: profile,
                },
            }],
        };
        let mut registry = TransformerRegistry::default();
        registry.register("cwebp", Arc::new(WebpTransformer));
        let full_out = dir.path().join("full-job");
        let (events, _) = tokio::sync::broadcast::channel(16);
        let report = compressor_core::job::run_job(
            &plan,
            &full_out,
            &registry,
            1,
            CancellationToken::new(),
            events,
        )
        .await?;
        assert!(report.failures.is_empty());
        assert!(report
            .skips
            .iter()
            .any(|skip| skip.outcome.contains("not smaller")));
        assert_eq!(
            std::fs::read(full_out.join("sprite.png"))?,
            std::fs::read(&source)?
        );
        let manifest: compressor_core::Manifest =
            serde_json::from_slice(&std::fs::read(full_out.join(".compressor/manifest.json"))?)?;
        assert_eq!(manifest.tool_versions.len(), 2);
        assert!(manifest
            .tool_versions
            .iter()
            .any(|tool| tool.path.0.ends_with("cwebp") && !tool.version.is_empty()));
        Ok(())
    }

    #[tokio::test]
    async fn converted_jpeg_has_no_metadata_chunks() -> io::Result<()> {
        let fixture = compressor_test_fixtures::Fixture::new()?;
        let dir = tempfile::tempdir()?;
        let output = dir.path().join("result.webp");
        WebpTransformer
            .transform(
                &fixture.root().join("game/images/café.jpg"),
                &output,
                &ConvertSettings::Image(compressor_core::ResolvedSettings::default().image()),
                &CancellationToken::new(),
            )
            .await?;
        let info = Command::new("webpinfo").arg(&output).output()?;
        assert!(info.status.success());
        let info = String::from_utf8_lossy(&info.stdout);
        for chunk in ["Chunk EXIF", "Chunk ICCP", "Chunk XMP "] {
            assert!(!info.contains(chunk), "{chunk} in {info}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn cwebp_converts_fixture() -> io::Result<()> {
        let fixture = compressor_test_fixtures::Fixture::new()?;
        let out = tempfile::tempdir()?;
        let output = out.path().join("converted.webp");
        WebpTransformer
            .transform(
                &fixture.root().join("game/images/opaque.png"),
                &output,
                &ConvertSettings::Image(compressor_core::ResolvedSettings::default().image()),
                &CancellationToken::new(),
            )
            .await?;
        assert_eq!(crate::detect(&output)?, crate::ImageFormat::Webp);
        assert!(!WebpTransformer::version()?.is_empty());
        Ok(())
    }
}
