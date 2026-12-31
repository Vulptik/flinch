//! Why a file was refused.

use std::fmt;

/// Why a function that reads a JPEG refused it.
///
/// It says what to tell someone, not what exactly is wrong with the file.
/// Damage can look like something else: a changed byte can turn a header
/// into that of a kind of JPEG this crate does not read, or into that of a
/// frame over the limits.
///
/// ```
/// use smallpeg::Error;
///
/// let png = b"\x89PNG\r\n\x1a\n";
/// assert_eq!(smallpeg::decode_jpeg(png), Err(Error::NotJpeg));
/// ```
///
/// Where the reason does not matter, `.ok()` makes an `Option` of the
/// result.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Error {
    /// The data does not start as a JPEG does.
    NotJpeg,
    /// The file is cut short, or parts of it are missing or contradict each
    /// other. Other programs may still show some of the image, and so may
    /// [`decode_jpeg`](crate::decode_jpeg) where only the last scans of a
    /// progressive file are missing; [`optimize_jpeg`](crate::optimize_jpeg)
    /// refuses such a file.
    Damaged,
    /// The file may be fine, but this function cannot handle it. For
    /// example, it is arithmetic-coded or has 12-bit samples, or it is CMYK
    /// and was given to [`decode_jpeg`](crate::decode_jpeg):
    /// [`jpeg_info`](crate::jpeg_info) tells the number of components.
    Unsupported,
    /// The frame or the number of scans is over the
    /// [`Limits`](crate::Limits), or over what this crate can hold.
    TooLarge,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Error::NotJpeg => "not a JPEG",
            Error::Damaged => "damaged or incomplete JPEG",
            Error::Unsupported => "unsupported kind of JPEG",
            Error::TooLarge => "JPEG over the size limits",
        })
    }
}

impl std::error::Error for Error {}

/// Whether the data starts as a JPEG does, with an SOI marker.
pub(crate) fn check_start(data: &[u8]) -> Result<(), Error> {
    if data.starts_with(&[0xFF, 0xD8]) {
        Ok(())
    } else {
        Err(Error::NotJpeg)
    }
}

#[cfg(test)]
mod tests {
    use super::Error::{self, *};
    use crate::*;

    /// What each function that reads a JPEG says of a file, `None` where it
    /// takes it: info, strip, decode, CMYK, optimize, baseline, upright.
    fn reasons(jpeg: &[u8]) -> [Option<Error>; 7] {
        [
            jpeg_info(jpeg).err(),
            strip_metadata(jpeg).err(),
            decode_jpeg(jpeg).err(),
            decode_cmyk(jpeg).err(),
            optimize_jpeg(jpeg).err(),
            optimize_jpeg_baseline(jpeg).err(),
            upright_jpeg(jpeg).err(),
        ]
    }

    /// A baseline file and where its frame header starts.
    fn file() -> (Vec<u8>, usize) {
        let rgb: Vec<u8> = (0..64 * 48 * 3).map(|i| (i * i % 251) as u8).collect();
        let jpeg = Encoder::new(80).progressive(false).encode_rgb(&rgb, 64, 48);
        let sof = jpeg.windows(2).position(|w| w == [0xFF, 0xC0]).unwrap();
        (jpeg, sof)
    }

    #[test]
    fn other_data_is_not_a_jpeg() {
        for data in [&b""[..], b"\xff", b"GIF89a", b"\0\xff\xd8\xff\xd9"] {
            assert_eq!(reasons(data), [Some(NotJpeg); 7], "{data:?}");
        }
    }

    #[test]
    fn a_file_cut_short_is_damaged() {
        let (jpeg, sof) = file();
        for n in 2..sof {
            assert_eq!(reasons(&jpeg[..n]), [Some(Damaged); 7], "{n}");
        }
        // In the image data: the headers are whole.
        let half = reasons(&jpeg[..jpeg.len() - 200]);
        assert_eq!(half[0], None);
        assert_eq!(half[1..], [Some(Damaged); 6]);
    }

    #[test]
    fn kinds_of_jpeg_not_handled_are_unsupported() {
        let (jpeg, sof) = file();
        let edit = |at: usize, v: &[u8]| {
            let mut j = jpeg.clone();
            j[at..at + v.len()].copy_from_slice(v);
            j
        };
        // Lossless and arithmetic coding, JPEG-LS, 12-bit samples, and a height that
        // comes after the first scan. Removing metadata needs none of that.
        for j in [
            edit(sof + 1, &[0xC3]),
            edit(sof + 1, &[0xC9]),
            edit(sof + 1, &[0xF7]),
            edit(sof + 4, &[12]),
            edit(sof + 5, &[0, 0]),
        ] {
            let mut want = [Some(Unsupported); 7];
            want[1] = None;
            assert_eq!(reasons(&j), want, "{:?}", &j[sof..sof + 7]);
        }
    }

    #[test]
    fn the_wrong_decoder_says_unsupported() {
        let (jpeg, _) = file();
        assert_eq!(decode_cmyk(&jpeg), Err(Unsupported));
        let cmyk = Encoder::new(80).encode_cmyk(&[90; 16 * 16 * 4], 16, 16, None);
        assert_eq!(decode_jpeg(&cmyk), Err(Unsupported));
        #[cfg(feature = "jxl")]
        assert_eq!(jpeg_to_jxl(&cmyk), Err(Unsupported));
    }

    #[test]
    fn a_huge_frame_is_too_large() {
        let (mut jpeg, sof) = file();
        jpeg[sof + 5..sof + 9].fill(0xFF);
        let t = Some(TooLarge);
        assert_eq!(reasons(&jpeg), [None, None, t, t, t, t, t]);
    }

    #[test]
    fn works_as_a_boxed_error() {
        fn read(data: &[u8]) -> Result<u32, Box<dyn std::error::Error + Send + Sync>> {
            Ok(decode_jpeg(data)?.width)
        }
        assert_eq!(read(b"GIF89a").unwrap_err().to_string(), "not a JPEG");
    }
}
