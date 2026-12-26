//! Elevation sample formats found in DEM GeoTIFFs.
//!
//! Everything downstream of the readers works on `f32` metres, but the files do not:
//! LiDAR products are usually Float32, while SRTM, ASTER and ALOS tiles are Int16.
//! `SampleKind` says how one sample is stored, so both decode paths (the tiff crate's
//! `read_chunk` and our own LZW reader) can hand back `f32`.

use std::io::{Read, Seek};

use tiff::decoder::{Decoder, DecodingResult};
use tiff::tags::Tag;

use crate::DemError;
use crate::lzw_lenient::SampleByteOrder;

/// Storage format of one elevation sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SampleKind {
    I16,
    U16,
    I32,
    U32,
    F32,
    F64,
}

impl SampleKind {
    /// Read the sample format of the decoder's current IFD. Errors on anything that is
    /// not a single-band 16/32/64-bit grid — an RGB or 8-bit image is a picture, not
    /// elevation, and decoding it as one would render noise.
    pub(crate) fn from_decoder<R: Read + Seek>(decoder: &mut Decoder<R>) -> Result<Self, DemError> {
        // Defaults per the TIFF 6.0 spec: 1 sample per pixel, unsigned integer.
        let bands = decoder.get_tag_u32(Tag::SamplesPerPixel).unwrap_or(1);
        let bits = decoder.get_tag_u32_vec(Tag::BitsPerSample)?;
        let bits = bits.first().copied().unwrap_or(1);
        let format = decoder
            .get_tag_u32_vec(Tag::SampleFormat)
            .ok()
            .and_then(|v| v.first().copied())
            .unwrap_or(1);

        match (bands, format, bits) {
            (1, 1, 16) => Ok(Self::U16),
            (1, 1, 32) => Ok(Self::U32),
            (1, 2, 16) => Ok(Self::I16),
            (1, 2, 32) => Ok(Self::I32),
            (1, 3, 32) => Ok(Self::F32),
            (1, 3, 64) => Ok(Self::F64),
            _ => {
                let kind = match format {
                    1 => "unsigned",
                    2 => "signed",
                    3 => "float",
                    _ => "unknown-format",
                };
                Err(format!(
                    "not an elevation grid: {bands} band(s) of {bits}-bit {kind} samples \
                     (expected one band of 16/32-bit integers or 32/64-bit floats)"
                )
                .into())
            }
        }
    }

    pub(crate) fn bytes(self) -> usize {
        match self {
            Self::I16 | Self::U16 => 2,
            Self::I32 | Self::U32 | Self::F32 => 4,
            Self::F64 => 8,
        }
    }

    pub(crate) fn is_float(self) -> bool {
        matches!(self, Self::F32 | Self::F64)
    }

    /// Decode one sample. `bytes` must hold exactly `self.bytes()` bytes.
    #[inline]
    pub(crate) fn decode(self, bytes: &[u8], order: SampleByteOrder) -> f32 {
        macro_rules! read {
            ($ty:ty) => {{
                let raw = bytes.try_into().expect("sample slice has the wrong width");
                match order {
                    SampleByteOrder::LittleEndian => <$ty>::from_le_bytes(raw),
                    SampleByteOrder::BigEndian => <$ty>::from_be_bytes(raw),
                }
            }};
        }
        match self {
            Self::I16 => read!(i16) as f32,
            Self::U16 => read!(u16) as f32,
            Self::I32 => read!(i32) as f32,
            Self::U32 => read!(u32) as f32,
            Self::F32 => read!(f32),
            Self::F64 => read!(f64) as f32,
        }
    }
}

/// Convert whatever the tiff crate decoded into `f32` metres.
pub(crate) fn samples_to_f32(decoded: DecodingResult) -> Result<Vec<f32>, DemError> {
    Ok(match decoded {
        // The common LiDAR case: no copy.
        DecodingResult::F32(v) => v,
        DecodingResult::F64(v) => v.into_iter().map(|s| s as f32).collect(),
        DecodingResult::I16(v) => v.into_iter().map(f32::from).collect(),
        DecodingResult::U16(v) => v.into_iter().map(f32::from).collect(),
        DecodingResult::I32(v) => v.into_iter().map(|s| s as f32).collect(),
        DecodingResult::U32(v) => v.into_iter().map(|s| s as f32).collect(),
        _ => return Err("unsupported elevation sample format".into()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_sample_kind_decodes_in_both_byte_orders() {
        use SampleByteOrder::{BigEndian, LittleEndian};
        let cases: [(SampleKind, Vec<u8>, f32); 6] = [
            (SampleKind::I16, (-430i16).to_le_bytes().to_vec(), -430.0),
            (SampleKind::U16, 40_000u16.to_le_bytes().to_vec(), 40_000.0),
            (SampleKind::I32, (-5i32).to_le_bytes().to_vec(), -5.0),
            (SampleKind::U32, 8_848u32.to_le_bytes().to_vec(), 8_848.0),
            (SampleKind::F32, 3_258.5f32.to_le_bytes().to_vec(), 3_258.5),
            (SampleKind::F64, 3_258.5f64.to_le_bytes().to_vec(), 3_258.5),
        ];
        for (kind, le, want) in cases {
            assert_eq!(le.len(), kind.bytes(), "{kind:?}");
            assert_eq!(kind.decode(&le, LittleEndian), want, "{kind:?}");
            let be: Vec<u8> = le.into_iter().rev().collect();
            assert_eq!(kind.decode(&be, BigEndian), want, "{kind:?} big-endian");
        }
    }

    #[test]
    fn decoded_images_become_f32() {
        let ok = |d| samples_to_f32(d).unwrap();
        assert_eq!(ok(DecodingResult::I16(vec![-430, 0])), [-430.0, 0.0]);
        assert_eq!(ok(DecodingResult::U16(vec![40_000])), [40_000.0]);
        assert_eq!(ok(DecodingResult::I32(vec![-5])), [-5.0]);
        assert_eq!(ok(DecodingResult::U32(vec![8_848])), [8_848.0]);
        assert_eq!(ok(DecodingResult::F32(vec![1.5])), [1.5]);
        assert_eq!(ok(DecodingResult::F64(vec![1.5])), [1.5]);
        assert!(samples_to_f32(DecodingResult::U8(vec![1])).is_err());
    }
}
