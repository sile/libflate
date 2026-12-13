use crate::bit;
use crate::huffman;
use crate::huffman::Builder;
use crate::lz77;
use alloc::{boxed::Box, vec::Vec};
use core::{cmp, iter, ops::Range};
use no_std_io2::io;

const FIXED_LITERAL_OR_LENGTH_CODE_TABLE: [(u8, Range<u16>, u16); 4] = [
    (8, 000..144, 0b0_0011_0000),
    (9, 144..256, 0b1_1001_0000),
    (7, 256..280, 0b0_0000_0000),
    (8, 280..288, 0b0_1100_0000),
];

pub(crate) const BITWIDTH_CODE_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

const END_OF_BLOCK: u16 = 256;

const LENGTH_TABLE: [(u16, u8); 29] = [
    (3, 0),
    (4, 0),
    (5, 0),
    (6, 0),
    (7, 0),
    (8, 0),
    (9, 0),
    (10, 0),
    (11, 1),
    (13, 1),
    (15, 1),
    (17, 1),
    (19, 2),
    (23, 2),
    (27, 2),
    (31, 2),
    (35, 3),
    (43, 3),
    (51, 3),
    (59, 3),
    (67, 4),
    (83, 4),
    (99, 4),
    (115, 4),
    (131, 5),
    (163, 5),
    (195, 5),
    (227, 5),
    (258, 0),
];

const MAX_DISTANCE_CODE_COUNT: usize = 30;

const DISTANCE_TABLE: [(u16, u8); 30] = [
    (1, 0),
    (2, 0),
    (3, 0),
    (4, 0),
    (5, 1),
    (7, 1),
    (9, 2),
    (13, 2),
    (17, 3),
    (25, 3),
    (33, 4),
    (49, 4),
    (65, 5),
    (97, 5),
    (129, 6),
    (193, 6),
    (257, 7),
    (385, 7),
    (513, 8),
    (769, 8),
    (1025, 9),
    (1537, 9),
    (2049, 10),
    (3073, 10),
    (4097, 11),
    (6145, 11),
    (8193, 12),
    (12_289, 12),
    (16_385, 13),
    (24_577, 13),
];

#[derive(Debug, PartialEq, Eq)]
pub enum Symbol {
    EndOfBlock,
    Code(lz77::Code),
}
impl Symbol {
    pub fn code(&self) -> u16 {
        match *self {
            Symbol::Code(lz77::Code::Literal(b)) => u16::from(b),
            Symbol::EndOfBlock => 256,
            Symbol::Code(lz77::Code::Pointer { length, .. }) => match length {
                3..=10 => 257 + length - 3,
                11..=18 => 265 + (length - 11) / 2,
                19..=34 => 269 + (length - 19) / 4,
                35..=66 => 273 + (length - 35) / 8,
                67..=130 => 277 + (length - 67) / 16,
                131..=257 => 281 + (length - 131) / 32,
                258 => 285,
                _ => unreachable!(),
            },
        }
    }
    pub fn extra_lengh(&self) -> Option<(u8, u16)> {
        if let Symbol::Code(lz77::Code::Pointer { length, .. }) = *self {
            match length {
                3..=10 | 258 => None,
                11..=18 => Some((1, (length - 11) % 2)),
                19..=34 => Some((2, (length - 19) % 4)),
                35..=66 => Some((3, (length - 35) % 8)),
                67..=130 => Some((4, (length - 67) % 16)),
                131..=257 => Some((5, (length - 131) % 32)),
                _ => unreachable!(),
            }
        } else {
            None
        }
    }
    pub fn distance(&self) -> Option<(u8, u8, u16)> {
        if let Symbol::Code(lz77::Code::Pointer {
            backward_distance: distance,
            ..
        }) = *self
        {
            if distance <= 4 {
                Some((distance as u8 - 1, 0, 0))
            } else {
                let mut extra_bits = 1;
                let mut code = 4;
                let mut base = 4;
                while base * 2 < distance {
                    extra_bits += 1;
                    code += 2;
                    base *= 2;
                }
                let half = base / 2;
                let delta = distance - base - 1;
                if distance <= base + half {
                    Some((code, extra_bits, delta % half))
                } else {
                    Some((code + 1, extra_bits, delta % half))
                }
            }
        } else {
            None
        }
    }
}
impl From<lz77::Code> for Symbol {
    fn from(code: lz77::Code) -> Self {
        Symbol::Code(code)
    }
}

#[derive(Debug)]
pub struct Encoder {
    literal: huffman::Encoder,
    distance: huffman::Encoder,
}
impl Encoder {
    pub fn encode<W>(&self, writer: &mut bit::BitWriter<W>, symbol: &Symbol) -> io::Result<()>
    where
        W: io::Write,
    {
        self.literal.encode(writer, symbol.code())?;
        if let Some((bits, extra)) = symbol.extra_lengh() {
            writer.write_bits(bits, extra)?;
        }
        if let Some((code, bits, extra)) = symbol.distance() {
            self.distance.encode(writer, u16::from(code))?;
            if bits > 0 {
                writer.write_bits(bits, extra)?;
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct Decoder {
    literal: huffman::Decoder,
    distance: huffman::Decoder,
}
impl Decoder {
    #[inline(always)]
    pub fn decode_unchecked<R>(&self, reader: &mut bit::BitReader<R>) -> Symbol
    where
        R: io::Read,
    {
        let mut symbol = self.decode_literal_or_length(reader);
        if let Symbol::Code(lz77::Code::Pointer {
            ref mut backward_distance,
            ..
        }) = symbol
        {
            *backward_distance = self.decode_distance(reader);
        }
        symbol
    }
    #[inline(always)]
    fn decode_literal_or_length<R>(&self, reader: &mut bit::BitReader<R>) -> Symbol
    where
        R: io::Read,
    {
        let decoded = self.literal.decode_unchecked(reader);
        match decoded {
            0..=255 => Symbol::Code(lz77::Code::Literal(decoded as u8)),
            256 => Symbol::EndOfBlock,
            286 | 287 => {
                #[cfg(feature = "std")]
                let message = format!("The value {decoded} must not occur in compressed data");
                #[cfg(not(feature = "std"))]
                let message = "The value(s) [286, 287] must not occur in compressed data";
                reader.set_last_error(io::Error::new(io::ErrorKind::InvalidData, message));
                Symbol::EndOfBlock // dummy value
            }
            length_code => {
                let (base, extra_bits) = LENGTH_TABLE[length_code as usize - 257];
                let extra = reader.read_bits_unchecked(extra_bits);
                Symbol::Code(lz77::Code::Pointer {
                    length: base + extra,
                    backward_distance: 0,
                })
            }
        }
    }
    #[inline(always)]
    fn decode_distance<R>(&self, reader: &mut bit::BitReader<R>) -> u16
    where
        R: io::Read,
    {
        let decoded = self.distance.decode_unchecked(reader) as usize;
        let (base, extra_bits) = DISTANCE_TABLE[decoded];
        let extra = reader.read_bits_unchecked(extra_bits);
        base + extra
    }
}

pub trait HuffmanCodec {
    fn build(&self, symbols: &[Symbol]) -> io::Result<Encoder>;
    fn save<W>(&self, writer: &mut bit::BitWriter<W>, codec: &Encoder) -> io::Result<()>
    where
        W: io::Write;
    fn load<R>(&self, reader: &mut bit::BitReader<R>) -> io::Result<Decoder>
    where
        R: io::Read;
}

#[derive(Debug)]
pub struct FixedHuffmanCodec;
impl HuffmanCodec for FixedHuffmanCodec {
    #[allow(unused_variables)]
    fn build(&self, symbols: &[Symbol]) -> io::Result<Encoder> {
        let mut literal_builder = huffman::EncoderBuilder::new(288);
        for &(bitwidth, ref symbols, code_base) in &FIXED_LITERAL_OR_LENGTH_CODE_TABLE {
            for (code, symbol) in symbols
                .clone()
                .enumerate()
                .map(|(i, s)| (code_base + i as u16, s))
            {
                literal_builder.set_mapping(symbol, huffman::Code::new(bitwidth, code))?;
            }
        }

        let mut distance_builder = huffman::EncoderBuilder::new(30);
        for i in 0..30 {
            distance_builder.set_mapping(i, huffman::Code::new(5, i))?;
        }

        Ok(Encoder {
            literal: literal_builder.finish(),
            distance: distance_builder.finish(),
        })
    }
    #[allow(unused_variables)]
    fn save<W>(&self, writer: &mut bit::BitWriter<W>, codec: &Encoder) -> io::Result<()>
    where
        W: io::Write,
    {
        Ok(())
    }
    #[allow(unused_variables)]
    fn load<R>(&self, reader: &mut bit::BitReader<R>) -> io::Result<Decoder>
    where
        R: io::Read,
    {
        let mut literal_builder = huffman::DecoderBuilder::new(9, None, Some(END_OF_BLOCK));
        for &(bitwidth, ref symbols, code_base) in &FIXED_LITERAL_OR_LENGTH_CODE_TABLE {
            for (code, symbol) in symbols
                .clone()
                .enumerate()
                .map(|(i, s)| (code_base + i as u16, s))
            {
                literal_builder.set_mapping(symbol, huffman::Code::new(bitwidth, code))?;
            }
        }

        let mut distance_builder =
            huffman::DecoderBuilder::new(5, literal_builder.safely_peek_bitwidth(), None);
        for i in 0..30 {
            distance_builder.set_mapping(i, huffman::Code::new(5, i))?;
        }

        Ok(Decoder {
            literal: literal_builder.finish(),
            distance: distance_builder.finish(),
        })
    }
}

#[derive(Debug)]
pub struct DynamicHuffmanCodec;
impl HuffmanCodec for DynamicHuffmanCodec {
    fn build(&self, symbols: &[Symbol]) -> io::Result<Encoder> {
        if is_empty_block(symbols) {
            return build_empty_block_encoder();
        }

        let mut literal_counts = [0; 286];
        let mut distance_counts = [0; 30];
        let mut empty_distance_table = true;
        for s in symbols {
            literal_counts[s.code() as usize] += 1;
            if let Some((d, _, _)) = s.distance() {
                empty_distance_table = false;
                distance_counts[d as usize] += 1;
            }
        }
        if empty_distance_table {
            // Sets a dummy value because an empty distance table causes decoding error on Windows.
            //
            // See https://github.com/sile/libflate/issues/23 for more details.
            distance_counts[0] = 1;
        }
        Ok(Encoder {
            literal: huffman::EncoderBuilder::from_frequencies(&literal_counts, 15)?,
            distance: huffman::EncoderBuilder::from_frequencies(&distance_counts, 15)?,
        })
    }
    fn save<W>(&self, writer: &mut bit::BitWriter<W>, codec: &Encoder) -> io::Result<()>
    where
        W: io::Write,
    {
        let literal_code_count = cmp::max(257, codec.literal.used_max_symbol().unwrap_or(0) + 1);
        let distance_code_count = cmp::max(1, codec.distance.used_max_symbol().unwrap_or(0) + 1);
        if codec.literal.used_max_symbol() == Some(END_OF_BLOCK)
            && codec.distance.used_max_symbol() == Some(0)
            && codec.literal.lookup(0).width == EMPTY_BLOCK_CODE_LENGTH_BITWIDTH
            && codec.distance.lookup(0).width == EMPTY_BLOCK_CODE_LENGTH_BITWIDTH
        {
            // The empty block built by `build_empty_block_encoder`.
            return write_literal_bitwidth_huffman_code(
                writer,
                literal_code_count,
                distance_code_count,
                &EMPTY_BLOCK_CODE_LENGTHS,
            );
        }
        let codes = build_bitwidth_codes(codec, literal_code_count, distance_code_count);

        write_dynamic_huffman_code(writer, literal_code_count, distance_code_count, &codes)
    }
    fn load<R>(&self, reader: &mut bit::BitReader<R>) -> io::Result<Decoder>
    where
        R: io::Read,
    {
        let literal_code_count = reader.read_bits(5)? + 257;
        let distance_code_count = reader.read_bits(5)? + 1;
        let bitwidth_code_count = reader.read_bits(4)? + 4;

        if distance_code_count as usize > MAX_DISTANCE_CODE_COUNT {
            #[cfg(feature = "std")]
            let message = format!(
                "The value of HDIST is too big: max={MAX_DISTANCE_CODE_COUNT}, actual={distance_code_count}"
            );
            #[cfg(not(feature = "std"))]
            let message = "The value of HDIST is too big: max={MAX_DISTANCE_CODE_COUNT}";
            return Err(io::Error::new(io::ErrorKind::InvalidData, message));
        }

        let mut bitwidth_code_bitwidthes = [0; 19];
        for &i in BITWIDTH_CODE_ORDER
            .iter()
            .take(bitwidth_code_count as usize)
        {
            bitwidth_code_bitwidthes[i] = reader.read_bits(3)? as u8;
        }
        let bitwidth_decoder =
            huffman::DecoderBuilder::from_bitwidthes(&bitwidth_code_bitwidthes, Some(1), None)?;

        let mut literal_code_bitwidthes = Vec::with_capacity(literal_code_count as usize);
        while literal_code_bitwidthes.len() < literal_code_count as usize {
            let c = bitwidth_decoder.decode(reader)?;
            let last = literal_code_bitwidthes.last().cloned();
            literal_code_bitwidthes.extend(load_bitwidthes(reader, c, last)?);
        }

        let mut distance_code_bitwidthes = literal_code_bitwidthes
            .drain(literal_code_count as usize..)
            .collect::<Vec<_>>();
        while distance_code_bitwidthes.len() < distance_code_count as usize {
            let c = bitwidth_decoder.decode(reader)?;
            let last = distance_code_bitwidthes
                .last()
                .cloned()
                .or_else(|| literal_code_bitwidthes.last().cloned());
            distance_code_bitwidthes.extend(load_bitwidthes(reader, c, last)?);
        }
        if distance_code_bitwidthes.len() > distance_code_count as usize {
            #[cfg(feature = "std")]
            let message = format!(
                "The length of `distance_code_bitwidthes` is too large: actual={}, expected={}",
                distance_code_bitwidthes.len(),
                distance_code_count
            );
            #[cfg(not(feature = "std"))]
            let message = "The length of `distance_code_bitwidthes` is too large";
            return Err(io::Error::new(io::ErrorKind::InvalidData, message));
        }

        let literal = huffman::DecoderBuilder::from_bitwidthes(
            &literal_code_bitwidthes,
            None,
            Some(END_OF_BLOCK),
        )?;
        let distance = huffman::DecoderBuilder::from_bitwidthes(
            &distance_code_bitwidthes,
            Some(literal.safely_peek_bitwidth()),
            None,
        )?;
        Ok(Decoder { literal, distance })
    }
}

/// The literal/length code used by an empty (end-of-block only) dynamic block.
///
/// Symbol 0 and the end-of-block symbol get the 1-bit codes `0` and `1`, so the
/// code is complete, and the literal/length code count is the lowest value RFC
/// 1951 permits (`HLIT = 257`).
const EMPTY_BLOCK_LITERAL_BITWIDTHS: [u8; 257] = {
    let mut bitwidthes = [0; 257];
    bitwidthes[END_OF_BLOCK as usize] = 1;
    bitwidthes[0] = 1;
    bitwidthes
};

/// The distance code used by an empty block: a single 1-bit code.
///
/// An empty block never emits a distance, but `HDIST` must be at least 1, so
/// the distance code cannot be truncated to nothing; a single 1-bit symbol is
/// what a code over one symbol may use at most.
pub(crate) const EMPTY_BLOCK_DISTANCE_BITWIDTHS: [u8; 1] = [1];

/// The maximum code length that appears in the empty block's code lengths.
const EMPTY_BLOCK_CODE_LENGTH_BITWIDTH: u8 = 1;

/// The code lengths the empty block's header writes down.
///
/// The literal/length code lengths (`HLIT = 257`) followed by the distance code
/// length (`HDIST = 1`).
const EMPTY_BLOCK_CODE_LENGTHS: [u8; 258] = {
    let mut lengths = [0; 258];
    let mut i = 0;
    while i < 257 {
        lengths[i] = EMPTY_BLOCK_LITERAL_BITWIDTHS[i];
        i += 1;
    }
    lengths[257] = EMPTY_BLOCK_DISTANCE_BITWIDTHS[0];
    lengths
};

/// Returns `true` if the block contains nothing but the end-of-block symbol.
///
/// Such a block is emitted at the end of every stream (`Encoder::finish`) and
/// whenever there is nothing left to flush.
fn is_empty_block(symbols: &[Symbol]) -> bool {
    symbols.iter().all(|s| *s == Symbol::EndOfBlock)
}

/// Builds the encoder for an empty dynamic block.
///
/// With only the end-of-block symbol in use, a length-limited Huffman code
/// degenerates to the single 1-bit code `0`, which is incomplete (it leaves the
/// other half of the code space unassigned). RFC 1951 does not clearly allow
/// this, and strict decoders such as `fdeflate` (used by the `png` crate) and
/// Wuffs reject it (see issue #94).
///
/// A block that only contains the end-of-block symbol carries no information
/// anyway, so its code tables are fixed here instead of being derived from
/// frequencies: the literal/length code gets the two-symbol complete code
/// `{0 => "0", 256 => "1"}`, where symbol 0 is never emitted, and the distance
/// code gets the single-symbol code `{0 => "0"}`.
fn build_empty_block_encoder() -> io::Result<Encoder> {
    Ok(Encoder {
        literal: huffman::EncoderBuilder::from_bitwidthes(&EMPTY_BLOCK_LITERAL_BITWIDTHS)?,
        distance: huffman::EncoderBuilder::from_bitwidthes(&EMPTY_BLOCK_DISTANCE_BITWIDTHS)?,
    })
}

/// Builds the code length sequence of a complete code that is small enough to
/// be written literally.
///
/// Every code length of a complete code is at most `ceil(log2(symbol_count))`,
/// so when that fits in 4 bits (4 or fewer symbols) all lengths can be written
/// as 0..=15 literals (`16`, `17` and `18` are only run-length codes and would
/// not be needed). Such a code is small enough to be written without deriving
/// a code length code from frequencies, which keeps the empty block's header
/// deterministic and, above all, complete.
fn literal_bitwidth_codes(bitwidthes: &[u8]) -> Vec<(u8, u8, u8)> {
    bitwidthes.iter().map(|&width| (width, 0, 0)).collect()
}

/// Writes the header of a dynamic block whose code lengths are all literals.
fn write_literal_bitwidth_huffman_code<W>(
    writer: &mut bit::BitWriter<W>,
    literal_code_count: u16,
    distance_code_count: u16,
    bitwidthes: &[u8],
) -> io::Result<()>
where
    W: io::Write,
{
    write_dynamic_huffman_code(
        writer,
        literal_code_count,
        distance_code_count,
        &literal_bitwidth_codes(bitwidthes),
    )
}

/// Writes the header of a dynamic block: the code counts, the code length code
/// and the code lengths of the literal/length and distance codes.
///
/// `codes` is the code length sequence, i.e. a list of `(code, extra bits,
/// extra value)` entries where `0..=15` are code lengths and `16..=18` are the
/// run-length codes of RFC 1951.
fn write_dynamic_huffman_code<W>(
    writer: &mut bit::BitWriter<W>,
    literal_code_count: u16,
    distance_code_count: u16,
    codes: &[(u8, u8, u8)],
) -> io::Result<()>
where
    W: io::Write,
{
    let mut code_counts = [0; 19];
    for x in codes {
        code_counts[x.0 as usize] += 1;
    }
    let bitwidth_encoder = huffman::EncoderBuilder::from_frequencies(&code_counts, 7)?;

    let bitwidth_code_count = cmp::max(
        4,
        BITWIDTH_CODE_ORDER
            .iter()
            .rev()
            .position(|&i| code_counts[i] != 0 && bitwidth_encoder.lookup(i as u16).width > 0)
            .map_or(0, |trailing_zeros| 19 - trailing_zeros),
    ) as u16;
    writer.write_bits(5, literal_code_count - 257)?;
    writer.write_bits(5, distance_code_count - 1)?;
    writer.write_bits(4, bitwidth_code_count - 4)?;
    for &i in BITWIDTH_CODE_ORDER
        .iter()
        .take(bitwidth_code_count as usize)
    {
        let width = if code_counts[i] == 0 {
            0
        } else {
            u16::from(bitwidth_encoder.lookup(i as u16).width)
        };
        writer.write_bits(3, width)?;
    }
    for &(code, bits, extra) in codes {
        bitwidth_encoder.encode(writer, u16::from(code))?;
        if bits > 0 {
            writer.write_bits(bits, u16::from(extra))?;
        }
    }
    Ok(())
}

pub(crate) fn load_bitwidthes<R>(
    reader: &mut bit::BitReader<R>,
    code: u16,
    last: Option<u8>,
) -> io::Result<Box<dyn Iterator<Item = u8>>>
where
    R: io::Read,
{
    Ok(match code {
        0..=15 => Box::new(iter::once(code as u8)),
        16 => {
            let count = reader.read_bits(2)? + 3;
            let last = last.ok_or_else(|| invalid_data_error!("No preceding value"))?;
            Box::new(iter::repeat_n(last, count as usize))
        }
        17 => {
            let zeros = reader.read_bits(3)? + 3;
            Box::new(iter::repeat_n(0, zeros as usize))
        }
        18 => {
            let zeros = reader.read_bits(7)? + 11;
            Box::new(iter::repeat_n(0, zeros as usize))
        }
        _ => unreachable!(),
    })
}

fn build_bitwidth_codes(
    codec: &Encoder,
    literal_code_count: u16,
    distance_code_count: u16,
) -> Vec<(u8, u8, u8)> {
    struct RunLength {
        value: u8,
        count: usize,
    }

    let mut run_lens: Vec<RunLength> = Vec::new();
    for &(e, size) in &[
        (&codec.literal, literal_code_count),
        (&codec.distance, distance_code_count),
    ] {
        for (i, c) in (0..size).map(|x| e.lookup(x).width).enumerate() {
            if i > 0 && run_lens.last().is_some_and(|s| s.value == c) {
                run_lens.last_mut().unwrap().count += 1;
            } else {
                run_lens.push(RunLength { value: c, count: 1 })
            }
        }
    }

    let mut codes: Vec<(u8, u8, u8)> = Vec::new();
    for r in run_lens {
        if r.value == 0 {
            let mut c = r.count;
            while c >= 11 {
                let n = cmp::min(138, c) as u8;
                codes.push((18, 7, n - 11));
                c -= n as usize;
            }
            if c >= 3 {
                codes.push((17, 3, c as u8 - 3));
                c = 0;
            }
            for _ in 0..c {
                codes.push((0, 0, 0));
            }
        } else {
            codes.push((r.value, 0, 0));
            let mut c = r.count - 1;
            while c >= 3 {
                let n = cmp::min(6, c) as u8;
                codes.push((16, 2, n - 3));
                c -= n as usize;
            }
            for _ in 0..c {
                codes.push((r.value, 0, 0));
            }
        }
    }
    codes
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every code of a complete code fills the whole code space.
    fn assert_complete(bitwidthes: &[u8]) {
        let max = *bitwidthes.iter().max().expect("no code lengths");
        let assigned: usize = bitwidthes
            .iter()
            .filter(|&&width| width > 0)
            .map(|&width| 1usize << (max - width))
            .sum();
        assert_eq!(
            assigned,
            1usize << max,
            "code is incomplete: {bitwidthes:?}"
        );
    }

    /// An empty block used to declare a literal/length code whose only symbol
    /// was the end-of-block symbol, at length 1. That code is incomplete, and
    /// strict decoders such as `fdeflate` and Wuffs reject it. See issue #94.
    #[test]
    fn empty_block_literal_code_is_complete() {
        assert_complete(&EMPTY_BLOCK_LITERAL_BITWIDTHS);
        assert_eq!(EMPTY_BLOCK_LITERAL_BITWIDTHS.len(), 257);
        assert_eq!(EMPTY_BLOCK_LITERAL_BITWIDTHS[0], 1);
        assert_eq!(EMPTY_BLOCK_LITERAL_BITWIDTHS[END_OF_BLOCK as usize], 1);
        // The unused symbol takes the other half of the code space.
        assert_eq!(
            EMPTY_BLOCK_LITERAL_BITWIDTHS
                .iter()
                .filter(|&&w| w > 0)
                .count(),
            2
        );
    }

    /// `HDIST` must be at least 1, and an empty block emits no distance at all,
    /// so a single 1-bit symbol is all the distance code needs to be.
    #[test]
    fn empty_block_distance_code_is_a_single_short_code() {
        assert_eq!(EMPTY_BLOCK_DISTANCE_BITWIDTHS, [1]);
    }

    /// The header's code length sequence is what the two code tables above
    /// say.
    #[test]
    fn empty_block_code_lengths_match_the_code_tables() {
        assert_eq!(
            &EMPTY_BLOCK_CODE_LENGTHS[..257],
            &EMPTY_BLOCK_LITERAL_BITWIDTHS
        );
        assert_eq!(
            &EMPTY_BLOCK_CODE_LENGTHS[257..],
            &EMPTY_BLOCK_DISTANCE_BITWIDTHS
        );
    }

    /// Two symbols are small enough for the code lengths to be short literals.
    #[test]
    fn empty_block_code_lengths_are_written_as_literals() {
        // All of the empty block's code lengths must be cheap literal 0..=15
        // values, which is what lets `save` skip the run-length encoding.
        assert!(matches!(EMPTY_BLOCK_CODE_LENGTH_BITWIDTH, 1..=4));
        let codes = literal_bitwidth_codes(&EMPTY_BLOCK_CODE_LENGTHS);
        assert_eq!(codes.len(), EMPTY_BLOCK_CODE_LENGTHS.len());
        assert!(
            codes
                .iter()
                .all(|&(code, bits, extra)| code <= 15 && bits == 0 && extra == 0)
        );
    }

    /// A block that carries data must not be mistaken for an empty one.
    #[test]
    fn non_empty_block_is_not_treated_as_empty() {
        assert!(is_empty_block(&[Symbol::EndOfBlock]));
        assert!(!is_empty_block(&[
            Symbol::Code(lz77::Code::Literal(0)),
            Symbol::EndOfBlock
        ]));
        assert!(!is_empty_block(&[Symbol::Code(lz77::Code::Pointer {
            length: 3,
            backward_distance: 1
        })]));
    }
}
