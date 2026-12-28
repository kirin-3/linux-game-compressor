//! Decoded source images, shared between encoding an image and checking the result.
use std::{fs, io, path::Path, sync::Arc};

/// Above this, holding the pixels while an encoder also holds them costs too
/// much memory, so the encoder reads the file and the check decodes it later.
const SHARED_PIXELS: u64 = 64_000_000;

/// 8-bit RGB or RGBA pixels, kept as the PAM file that cwebp reads from stdin.
pub(crate) struct Pixels {
    pam: Arc<Vec<u8>>,
    header: usize,
    width: usize,
    height: usize,
    /// Bytes per pixel, 3 or 4.
    depth: usize,
}

/// Pixels that a decoder wrote as a PAM file.
pub(crate) struct Decoded<'a> {
    pub width: usize,
    pub height: usize,
    depth: usize,
    data: &'a [u8],
}

fn opaque(pixel: &[u8]) -> u8 {
    pixel.get(3).copied().unwrap_or(255)
}

impl Pixels {
    fn decode(bytes: &[u8]) -> io::Result<Self> {
        let image = image::ImageReader::new(io::Cursor::new(bytes))
            .with_guessed_format()?
            .decode()
            .map_err(|e| io::Error::other(format!("decode failed: {e}")))?;
        let (width, height) = (image.width() as usize, image.height() as usize);
        let (depth, kind, data) = if image.color().has_alpha() {
            (4, "RGB_ALPHA", image.into_rgba8().into_raw())
        } else {
            (3, "RGB", image.into_rgb8().into_raw())
        };
        let mut pam = format!(
            "P7\nWIDTH {width}\nHEIGHT {height}\nDEPTH {depth}\nMAXVAL 255\nTUPLTYPE {kind}\nENDHDR\n"
        )
        .into_bytes();
        let header = pam.len();
        pam.reserve_exact(data.len());
        pam.extend_from_slice(&data);
        Ok(Self {
            pam: Arc::new(pam),
            header,
            width,
            height,
            depth,
        })
    }

    /// Decode any still image that the planner converts.
    pub fn read(path: &Path) -> io::Result<Self> {
        if matches!(
            crate::detect(path)?,
            crate::ImageFormat::AnimatedPng | crate::ImageFormat::AnimatedWebp
        ) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "animated image"));
        }
        Self::decode(&fs::read(path)?)
    }

    /// Take over pixels that dwebp wrote as a PAM file.
    pub fn from_pam(pam: Vec<u8>) -> io::Result<Self> {
        let decoded = parse_pam(&pam)?;
        let header = pam.len() - decoded.data.len();
        let (width, height, depth) = (decoded.width, decoded.height, decoded.depth);
        Ok(Self {
            pam: Arc::new(pam),
            header,
            width,
            height,
            depth,
        })
    }

    /// Decode a PNG only if cwebp would read exactly the same pixels from it.
    pub fn read_png_for_encoder(path: &Path) -> Option<Self> {
        let bytes = fs::read(path).ok()?;
        if !decodes_like_cwebp(&bytes) {
            return None;
        }
        Self::decode(&bytes).ok()
    }

    pub fn pam(&self) -> Arc<Vec<u8>> {
        self.pam.clone()
    }
    pub fn width(&self) -> usize {
        self.width
    }
    pub fn height(&self) -> usize {
        self.height
    }
    fn pixels(&self) -> std::slice::ChunksExact<'_, u8> {
        self.pam[self.header..].chunks_exact(self.depth)
    }
    pub fn has_transparency(&self) -> bool {
        self.depth == 4 && self.pixels().any(|pixel| pixel[3] < 255)
    }
    /// Whether every pixel that can be seen, and all transparency, is unchanged.
    pub fn same_visible_pixels(&self, other: &Decoded) -> bool {
        self.pixels()
            .zip(other.data.chunks_exact(other.depth))
            .all(|(a, b)| opaque(a) == opaque(b) && (opaque(a) == 0 || a[..3] == b[..3]))
    }
    /// Whether fully transparent pixels are still fully transparent.
    pub fn keeps_transparent_pixels(&self, other: &Decoded) -> bool {
        self.pixels()
            .zip(other.data.chunks_exact(other.depth))
            .all(|(a, b)| opaque(a) != 0 || opaque(b) == 0)
    }
}

pub fn parse_pam(bytes: &[u8]) -> io::Result<Decoded<'_>> {
    let invalid = |what: &str| io::Error::other(format!("decode failed: invalid PAM {what}"));
    let marker = b"ENDHDR\n";
    let end = bytes
        .windows(marker.len())
        .take(4096)
        .position(|part| part == marker)
        .ok_or_else(|| invalid("header"))?
        + marker.len();
    let header = std::str::from_utf8(&bytes[..end]).map_err(|_| invalid("header"))?;
    if !header.starts_with("P7\n") {
        return Err(invalid("signature"));
    }
    let number = |key: &str| {
        header
            .lines()
            .find_map(|line| line.strip_prefix(key)?.trim().parse::<usize>().ok())
            .ok_or_else(|| invalid("header"))
    };
    let (width, height) = (number("WIDTH ")?, number("HEIGHT ")?);
    let depth = number("DEPTH ")?;
    let data = &bytes[end..];
    if number("MAXVAL ")? != 255
        || !matches!(depth, 3 | 4)
        || width.checked_mul(height).and_then(|n| n.checked_mul(depth)) != Some(data.len())
    {
        return Err(invalid("data"));
    }
    Ok(Decoded {
        width,
        height,
        depth,
        data,
    })
}

/// Whether an image is small enough to hold its pixels while it is encoded.
pub(crate) fn can_share(path: &Path) -> bool {
    image::ImageReader::open(path)
        .and_then(|reader| reader.with_guessed_format())
        .ok()
        .and_then(|reader| reader.into_dimensions().ok())
        .is_some_and(|(width, height)| u64::from(width) * u64::from(height) <= SHARED_PIXELS)
}

/// cwebp drops the low byte of 16-bit samples and applies a PNG's gamma, which
/// the decoder here does not, so only files where neither happens qualify.
fn decodes_like_cwebp(png: &[u8]) -> bool {
    let mut position = 8;
    let mut srgb = false;
    let mut gamma = true;
    while let Some(header) = png.get(position..position + 8) {
        let length = u32::from_be_bytes(header[..4].try_into().unwrap()) as usize;
        let Some(data) = png.get(position + 8..position + 8 + length) else {
            return false;
        };
        match &header[4..] {
            b"IHDR" => {
                if data.get(8).is_none_or(|&bits| bits > 8) {
                    return false;
                }
            }
            b"sRGB" => srgb = true,
            // The standard 1/2.2, for which the correction does nothing.
            b"gAMA" => gamma = *data == 45_455u32.to_be_bytes(),
            b"iCCP" | b"cICP" => return false,
            b"IDAT" => return srgb || gamma,
            _ => {}
        }
        position += 12 + length;
    }
    false
}
