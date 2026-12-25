//! H.264 / HEVC bayt akışı yardımcıları.

use crate::proto::Codec;

/// Başlangıç kodları arasındaki NAL birimleri.
pub fn nals(b: &[u8]) -> Vec<&[u8]> {
    let mut starts = vec![];
    let mut i = 0;
    while i + 3 <= b.len() {
        if b[i + 2] > 1 {
            i += 3;
        } else if b[i] == 0 && b[i + 1] == 0 && b[i + 2] == 1 {
            starts.push(i);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (k, &s) in starts.iter().enumerate() {
        let mut e = starts.get(k + 1).copied().unwrap_or(b.len());
        // 4 baytlık başlangıç kodunun ilk sıfırı ve sondaki dolgu bize ait değil.
        while e > s + 3 && b[e - 1] == 0 {
            e -= 1;
        }
        if e > s + 3 {
            out.push(&b[s + 3..e]);
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Nal {
    Vps,
    Sps,
    Pps,
    Key,
    Slice,
    Other,
}

pub fn kind(codec: Codec, n: &[u8]) -> Nal {
    let Some(&b) = n.first() else { return Nal::Other };
    match codec {
        Codec::H264 => match b & 0x1f {
            7 => Nal::Sps,
            8 => Nal::Pps,
            5 => Nal::Key,
            1..=4 => Nal::Slice,
            _ => Nal::Other,
        },
        Codec::Hevc => match (b >> 1) & 0x3f {
            32 => Nal::Vps,
            33 => Nal::Sps,
            34 => Nal::Pps,
            16..=23 => Nal::Key,
            0..=15 => Nal::Slice,
            _ => Nal::Other,
        },
    }
}

pub fn has_key(codec: Codec, b: &[u8]) -> bool {
    nals(b).iter().any(|n| kind(codec, n) == Nal::Key)
}

/// Uzunluk önekli (VideoToolbox) örneği Annex B'ye çevirir.
pub fn from_avcc(mut s: &[u8], len_size: usize, out: &mut Vec<u8>) {
    while s.len() > len_size {
        let n = s[..len_size].iter().fold(0usize, |a, b| a << 8 | *b as usize);
        let Some(body) = s.get(len_size..len_size + n) else { break };
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(body);
        s = &s[len_size + n..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_and_roundtrips() {
        let sps = [0x67u8, 1, 0, 0, 3, 9];
        let idr = [0x65u8, 5, 6, 7];
        let mut avcc = vec![];
        for n in [&sps[..], &idr[..]] {
            avcc.extend_from_slice(&(n.len() as u32).to_be_bytes());
            avcc.extend_from_slice(n);
        }
        let mut b = vec![];
        from_avcc(&avcc, 4, &mut b);
        let v = nals(&b);
        assert_eq!(v, vec![&sps[..], &idr[..]]);
        assert_eq!(kind(Codec::H264, v[0]), Nal::Sps);
        assert!(has_key(Codec::H264, &b));
        // 3 baytlık başlangıç kodu
        assert_eq!(nals(&[0, 0, 1, 0x41, 9, 0, 0, 1, 0x68, 2]), vec![&[0x41u8, 9][..], &[0x68, 2]]);
        // kırık uzunluk çökmesin
        from_avcc(&[0, 0, 9, 9, 1], 4, &mut b);
    }
}
