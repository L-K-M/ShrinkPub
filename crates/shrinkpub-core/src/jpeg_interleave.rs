//! Turn the three one-component scans written by `jpeg-encoder` (when optimized
//! Huffman tables are enabled) into one interleaved baseline scan.
//!
//! The coded AC bits are kept verbatim; only the DC differences are coded
//! again in MCU order with the standard DC tables. Anything unexpected in the
//! input returns `None`, and the caller falls back to rewriting the picture
//! with standard tables in one interleaved scan.

const MAX_COMPONENTS: usize = 3;

const STD_DC_LUMA_LENGTHS: [u8; 16] = [
    0x00, 0x01, 0x05, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];
const STD_DC_LUMA_VALUES: [u8; 12] = [
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B,
];
const STD_DC_CHROMA_LENGTHS: [u8; 16] = [
    0x00, 0x03, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
];
const STD_DC_CHROMA_VALUES: [u8; 12] = [
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B,
];

#[derive(Clone)]
struct Huffman {
    lengths: [u8; 16],
    values: Vec<u8>,
    encode: [(u8, u16); 256],
    fast: [(u8, u8); 256],
    counts: [u32; 17],
    first_code: [u32; 17],
    first_index: [u32; 17],
}

impl Huffman {
    fn new(lengths: [u8; 16], values: Vec<u8>) -> Option<Self> {
        let total: usize = lengths.iter().map(|&count| count as usize).sum();
        if total == 0 || total != values.len() || values.len() > 256 {
            return None;
        }
        let mut encode = [(0u8, 0u16); 256];
        let mut counts = [0u32; 17];
        let mut first_code = [0u32; 17];
        let mut first_index = [0u32; 17];
        let mut code = 0u32;
        let mut index = 0usize;
        for len in 1..=16usize {
            let count = u32::from(lengths[len - 1]);
            counts[len] = count;
            first_code[len] = code;
            first_index[len] = index as u32;
            for _ in 0..count {
                let symbol = *values.get(index)? as usize;
                index += 1;
                if encode[symbol].0 != 0 || len >= 32 || code >= (1u32 << len) {
                    return None;
                }
                encode[symbol] = (len as u8, code as u16);
                code += 1;
            }
            code <<= 1;
        }
        let mut fast = [(0u8, 0u8); 256];
        for (symbol, &(len, code)) in encode.iter().enumerate() {
            if len == 0 || len > 8 {
                continue;
            }
            let shift = 8 - len as usize;
            let start = (usize::from(code)) << shift;
            let end = start + (1usize << shift);
            for slot in &mut fast[start..end] {
                *slot = (len, symbol as u8);
            }
        }
        Some(Self {
            lengths,
            values,
            encode,
            fast,
            counts,
            first_code,
            first_index,
        })
    }

    fn decode(&self, reader: &mut BitReader<'_>) -> Option<u8> {
        if reader.remaining() >= 8 {
            let peek = reader.peek_bits(8)? as usize;
            let (len, symbol) = self.fast[peek];
            if len > 0 {
                reader.skip_bits(usize::from(len))?;
                return Some(symbol);
            }
        }
        let mut code = 0u32;
        for len in 1..=16usize {
            code = (code << 1) | reader.read_bit()?;
            let count = self.counts[len];
            if count == 0 {
                continue;
            }
            let first = self.first_code[len];
            if code >= first && code < first + count {
                let index = (self.first_index[len] + (code - first)) as usize;
                return self.values.get(index).copied();
            }
        }
        None
    }

    fn code_for(&self, symbol: u8) -> Option<(u8, u16)> {
        let (len, code) = self.encode[usize::from(symbol)];
        (len > 0).then_some((len, code))
    }
}

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }
    fn remaining(&self) -> usize {
        self.data.len() * 8 - self.bit_pos
    }
    fn bit_at(&self, pos: usize) -> Option<u32> {
        let byte = *self.data.get(pos / 8)?;
        Some(u32::from((byte >> (7 - (pos & 7))) & 1))
    }
    fn read_bit(&mut self) -> Option<u32> {
        let bit = self.bit_at(self.bit_pos)?;
        self.bit_pos += 1;
        Some(bit)
    }
    fn peek_bits(&self, count: u8) -> Option<u32> {
        if usize::from(count) > self.remaining() {
            return None;
        }
        let mut value = 0u32;
        for offset in 0..usize::from(count) {
            value = (value << 1) | self.bit_at(self.bit_pos + offset)?;
        }
        Some(value)
    }
    fn read_bits(&mut self, count: u8) -> Option<u32> {
        let value = self.peek_bits(count)?;
        self.bit_pos += usize::from(count);
        Some(value)
    }
    fn skip_bits(&mut self, count: usize) -> Option<()> {
        if count > self.remaining() {
            return None;
        }
        self.bit_pos += count;
        Some(())
    }
    fn bit_pos(&self) -> usize {
        self.bit_pos
    }
    fn trailing_bits_are_ones(&self) -> bool {
        for pos in self.bit_pos..self.data.len() * 8 {
            if self.bit_at(pos) != Some(1) {
                return false;
            }
        }
        true
    }
}

struct BitWriter {
    out: Vec<u8>,
    buffer: u32,
    bits: u8,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            out: Vec::new(),
            buffer: 0,
            bits: 0,
        }
    }
    fn write_bits(&mut self, value: u32, count: u8) {
        if count == 0 {
            return;
        }
        let masked = if count >= 32 {
            value
        } else {
            value & ((1u32 << count) - 1)
        };
        self.buffer = (self.buffer << count) | masked;
        self.bits += count;
        while self.bits >= 8 {
            let shift = self.bits - 8;
            let byte = ((self.buffer >> shift) & 0xFF) as u8;
            self.out.push(byte);
            if byte == 0xFF {
                self.out.push(0);
            }
            self.bits -= 8;
            self.buffer = if self.bits == 0 {
                0
            } else {
                self.buffer & ((1u32 << self.bits) - 1)
            };
        }
    }
    fn write_bits_from(&mut self, source: &[u8], start: usize, end: usize) -> Option<()> {
        if start > end || end > source.len() * 8 {
            return None;
        }
        let mut pos = start;
        while pos < end {
            let chunk = (end - pos).min(24);
            let value = bits_from_bytes(source, pos, chunk)?;
            self.write_bits(value, chunk as u8);
            pos += chunk;
        }
        Some(())
    }
    fn finish(mut self) -> Vec<u8> {
        if self.bits > 0 {
            let pad = 8 - self.bits;
            self.write_bits((1u32 << pad) - 1, pad);
        }
        self.out
    }
}

fn bits_from_bytes(source: &[u8], start: usize, count: usize) -> Option<u32> {
    if count == 0 {
        return Some(0);
    }
    if count > 24 || start + count > source.len() * 8 {
        return None;
    }
    let byte_pos = start / 8;
    let bit_offset = start % 8;
    let bytes_needed = (bit_offset + count).div_ceil(8);
    if byte_pos + bytes_needed > source.len() {
        return None;
    }
    let mut acc = 0u64;
    for byte in &source[byte_pos..byte_pos + bytes_needed] {
        acc = (acc << 8) | u64::from(*byte);
    }
    let unused = bytes_needed * 8 - bit_offset - count;
    let value = (acc >> unused) & ((1u64 << count) - 1);
    Some(value as u32)
}

fn extend_sign(value: u32, bits: u8) -> i32 {
    if bits == 0 {
        0
    } else if value < (1u32 << (bits - 1)) {
        value as i32 - ((1i32 << bits) - 1)
    } else {
        value as i32
    }
}

struct Block {
    dc: i32,
    ac_start: usize,
    ac_end: usize,
}

struct Component {
    id: u8,
    h: u8,
    v: u8,
    dc_table: u8,
    ac_table: u8,
    cols: usize,
    rows: usize,
    blocks: Vec<Block>,
    scan_data: Vec<u8>,
}

struct ScanHeader {
    component: u8,
    dc_table: u8,
    ac_table: u8,
}

fn read_marker(data: &[u8], cursor: &mut usize) -> Option<u8> {
    if *cursor >= data.len() || data[*cursor] != 0xFF {
        return None;
    }
    while *cursor < data.len() && data[*cursor] == 0xFF {
        *cursor += 1;
    }
    let marker = *data.get(*cursor)?;
    *cursor += 1;
    Some(marker)
}

fn read_segment<'a>(data: &'a [u8], cursor: &mut usize) -> Option<&'a [u8]> {
    let length = usize::from(u16::from_be_bytes([
        *data.get(*cursor)?,
        *data.get(*cursor + 1)?,
    ]));
    if length < 2 {
        return None;
    }
    let payload = data.get(*cursor + 2..*cursor + length)?;
    *cursor += length;
    Some(payload)
}

fn read_entropy(data: &[u8], cursor: &mut usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let byte = *data.get(*cursor)?;
        if byte != 0xFF {
            out.push(byte);
            *cursor += 1;
            continue;
        }
        let next = *data.get(*cursor + 1)?;
        if next == 0x00 {
            out.push(0xFF);
            *cursor += 2;
            continue;
        }
        // Stop just before the marker's 0xFF so read_marker can consume it.
        let mut probe = *cursor + 1;
        while data.get(probe) == Some(&0xFF) {
            probe += 1;
        }
        *cursor = probe - 1;
        return Some(out);
    }
}

fn parse_scan_header(payload: &[u8]) -> Option<ScanHeader> {
    if payload.len() != 6 || payload[0] != 1 {
        return None;
    }
    let component = payload[1];
    let tables = payload[2];
    if payload[3] != 0 || payload[4] != 63 || payload[5] != 0 {
        return None;
    }
    Some(ScanHeader {
        component,
        dc_table: tables >> 4,
        ac_table: tables & 0x0F,
    })
}

pub(crate) fn interleave_three_scans(data: &[u8]) -> Option<Vec<u8>> {
    if data.get(0..2) != Some(&[0xFF, 0xD8]) {
        return None;
    }
    let mut cursor = 2usize;
    let mut prefix: Vec<u8> = Vec::new();
    let mut dht: [[Option<Huffman>; 4]; 2] = Default::default();
    let mut width = 0usize;
    let mut height = 0usize;
    let mut components: Vec<Component> = Vec::new();
    let mut saw_frame = false;
    let mut scan_count = 0usize;
    let mut saw_sos = false;

    loop {
        let marker = read_marker(data, &mut cursor)?;
        match marker {
            0xD9 => {
                if scan_count != MAX_COMPONENTS || cursor != data.len() {
                    return None;
                }
                break;
            }
            0xC0 => {
                if saw_frame || saw_sos {
                    return None;
                }
                saw_frame = true;
                let payload = read_segment(data, &mut cursor)?;
                if payload.len() < 8 || payload[0] != 8 {
                    return None;
                }
                height = usize::from(u16::from_be_bytes([payload[1], payload[2]]));
                width = usize::from(u16::from_be_bytes([payload[3], payload[4]]));
                let count = usize::from(payload[5]);
                if width == 0
                    || height == 0
                    || count != MAX_COMPONENTS
                    || payload.len() != 6 + count * 3
                {
                    return None;
                }
                for index in 0..count {
                    let base = 6 + index * 3;
                    let id = payload[base];
                    let sampling = payload[base + 1];
                    let h = sampling >> 4;
                    let v = sampling & 0x0F;
                    if index == 0 {
                        if !((h == 1 && v == 1) || (h == 2 && v == 2)) {
                            return None;
                        }
                    } else if h != 1 || v != 1 {
                        return None;
                    }
                    components.push(Component {
                        id,
                        h,
                        v,
                        dc_table: 0,
                        ac_table: 0,
                        cols: 0,
                        rows: 0,
                        blocks: Vec::new(),
                        scan_data: Vec::new(),
                    });
                }
                if components[0].h != components[0].v {
                    return None;
                }
                // Keep APP/DQT/SOF and similar segments raw; DHT is rebuilt.
                prefix.extend_from_slice(&[0xFF, marker]);
                prefix.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
                prefix.extend_from_slice(payload);
            }
            0xDB | 0xE0..=0xEF | 0xFE => {
                if saw_sos {
                    return None;
                }
                let payload = read_segment(data, &mut cursor)?;
                prefix.extend_from_slice(&[0xFF, marker]);
                prefix.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
                prefix.extend_from_slice(payload);
            }
            0xC4 => {
                let payload = read_segment(data, &mut cursor)?;
                parse_dht(payload, &mut dht)?;
            }
            0xDA => {
                if !saw_frame || scan_count >= MAX_COMPONENTS {
                    return None;
                }
                saw_sos = true;
                let payload = read_segment(data, &mut cursor)?;
                let header = parse_scan_header(payload)?;
                if header.dc_table > 3 || header.ac_table > 3 {
                    return None;
                }
                let index = components
                    .iter()
                    .position(|component| component.id == header.component)?;
                if components[index].ac_table != 0 && !components[index].scan_data.is_empty() {
                    return None;
                }
                components[index].dc_table = header.dc_table;
                components[index].ac_table = header.ac_table;
                let scan_data = read_entropy(data, &mut cursor)?;
                components[index].scan_data = scan_data;
                scan_count += 1;
            }
            _ => return None,
        }
    }

    // Decode the three scans now that every table and component is known.
    let max_h = components[0].h;
    let max_v = components[0].v;
    for component in &mut components {
        let h_scale = usize::from(max_h / component.h);
        let v_scale = usize::from(max_v / component.v);
        let luma_cols = width.div_ceil(8);
        let luma_rows = height.div_ceil(8);
        component.cols = luma_cols.div_ceil(h_scale);
        component.rows = luma_rows.div_ceil(v_scale);
        if component.cols == 0 || component.rows == 0 {
            return None;
        }
        let dc_table = dht[0][usize::from(component.dc_table)].as_ref()?;
        let ac_table = dht[1][usize::from(component.ac_table)].as_ref()?;
        let mut reader = BitReader::new(&component.scan_data);
        let mut previous_dc = 0i32;
        let total_blocks = component.cols * component.rows;
        component.blocks.reserve(total_blocks);
        for _ in 0..total_blocks {
            let category = dc_table.decode(&mut reader)?;
            if category > 15 {
                return None;
            }
            let extra = reader.read_bits(category)?;
            let diff = extend_sign(extra, category);
            previous_dc = previous_dc.checked_add(diff)?;
            let ac_start = reader.bit_pos();
            let mut position = 1usize;
            while position < 64 {
                let symbol = ac_table.decode(&mut reader)?;
                if symbol == 0x00 {
                    break;
                }
                if symbol == 0xF0 {
                    position += 16;
                    if position > 64 {
                        return None;
                    }
                    continue;
                }
                let run = usize::from(symbol >> 4);
                let size = symbol & 0x0F;
                if size == 0 {
                    return None;
                }
                position += run + 1;
                if position > 64 {
                    return None;
                }
                reader.skip_bits(usize::from(size))?;
                if position == 64 {
                    break;
                }
            }
            let ac_end = reader.bit_pos();
            component.blocks.push(Block {
                dc: previous_dc,
                ac_start,
                ac_end,
            });
        }
        if reader.remaining() > 7 || !reader.trailing_bits_are_ones() {
            return None;
        }
    }

    let luma_dc = Huffman::new(STD_DC_LUMA_LENGTHS, STD_DC_LUMA_VALUES.to_vec())?;
    let chroma_dc = Huffman::new(STD_DC_CHROMA_LENGTHS, STD_DC_CHROMA_VALUES.to_vec())?;
    let luma_ac = dht[1][0].as_ref()?;
    let chroma_ac = dht[1][1].as_ref()?;
    if components[0].ac_table != 0
        || components[1].ac_table != 1
        || components[2].ac_table != 1
        || components[0].dc_table != 0
        || components[1].dc_table != 1
        || components[2].dc_table != 1
    {
        return None;
    }
    if luma_ac.code_for(0x00).is_none() || chroma_ac.code_for(0x00).is_none() {
        return None;
    }

    let mut out = Vec::new();
    out.extend_from_slice(&[0xFF, 0xD8]);
    out.extend_from_slice(&prefix);
    write_dht(&mut out, 0, 0, &luma_dc)?;
    write_dht(&mut out, 1, 0, luma_ac)?;
    write_dht(&mut out, 0, 1, &chroma_dc)?;
    write_dht(&mut out, 1, 1, chroma_ac)?;

    // One interleaved SOS for all three components.
    let mut sos = vec![MAX_COMPONENTS as u8];
    for component in &components {
        sos.push(component.id);
        sos.push((component.dc_table << 4) | component.ac_table);
    }
    sos.extend_from_slice(&[0, 63, 0]);
    out.extend_from_slice(&[0xFF, 0xDA]);
    out.extend_from_slice(&((sos.len() + 2) as u16).to_be_bytes());
    out.extend_from_slice(&sos);

    let max_h = usize::from(max_h);
    let max_v = usize::from(max_v);
    let mcu_cols = width.div_ceil(8 * max_h);
    let mcu_rows = height.div_ceil(8 * max_v);
    let mut writer = BitWriter::new();
    let mut previous_dc = [0i32; MAX_COMPONENTS];

    for mcu_y in 0..mcu_rows {
        for mcu_x in 0..mcu_cols {
            for (index, component) in components.iter().enumerate() {
                let dc_table = if index == 0 { &luma_dc } else { &chroma_dc };
                let ac_table = if index == 0 { luma_ac } else { chroma_ac };
                for v_offset in 0..usize::from(component.v) {
                    for h_offset in 0..usize::from(component.h) {
                        let block_x = mcu_x * usize::from(component.h) + h_offset;
                        let block_y = mcu_y * usize::from(component.v) + v_offset;
                        if block_x < component.cols && block_y < component.rows {
                            let block = component.blocks.get(block_y * component.cols + block_x)?;
                            write_dc(&mut writer, block.dc - previous_dc[index], dc_table)?;
                            previous_dc[index] = block.dc;
                            writer.write_bits_from(
                                &component.scan_data,
                                block.ac_start,
                                block.ac_end,
                            )?;
                        } else {
                            // Padding blocks beyond the image only affect cropped
                            // pixels; a zero block is valid and cheap.
                            write_dc(&mut writer, -previous_dc[index], dc_table)?;
                            previous_dc[index] = 0;
                            let (len, code) = ac_table.code_for(0x00)?;
                            writer.write_bits(u32::from(code), len);
                        }
                    }
                }
            }
        }
    }
    out.extend_from_slice(&writer.finish());
    out.extend_from_slice(&[0xFF, 0xD9]);
    Some(out)
}

fn parse_dht(payload: &[u8], dht: &mut [[Option<Huffman>; 4]; 2]) -> Option<()> {
    let mut offset = 0usize;
    while offset < payload.len() {
        let info = *payload.get(offset)?;
        offset += 1;
        let class = usize::from(info >> 4);
        let id = usize::from(info & 0x0F);
        if class > 1 || id > 3 {
            return None;
        }
        let lengths_slice = payload.get(offset..offset + 16)?;
        offset += 16;
        let mut lengths = [0u8; 16];
        lengths.copy_from_slice(lengths_slice);
        let count: usize = lengths.iter().map(|&value| usize::from(value)).sum();
        let values = payload.get(offset..offset + count)?.to_vec();
        offset += count;
        dht[class][id] = Some(Huffman::new(lengths, values)?);
    }
    Some(())
}

fn write_dht(out: &mut Vec<u8>, class: u8, id: u8, table: &Huffman) -> Option<()> {
    let length = 1 + 16 + table.values.len();
    out.extend_from_slice(&[0xFF, 0xC4]);
    out.extend_from_slice(&((length + 2) as u16).to_be_bytes());
    out.push((class << 4) | id);
    out.extend_from_slice(&table.lengths);
    out.extend_from_slice(&table.values);
    Some(())
}

fn write_dc(writer: &mut BitWriter, difference: i32, table: &Huffman) -> Option<()> {
    let (category, value) = if difference == 0 {
        (0u8, 0u32)
    } else {
        let magnitude = difference.unsigned_abs();
        let category = (32 - magnitude.leading_zeros()) as u8;
        let value = if difference > 0 {
            difference as u32
        } else {
            ((difference - 1) as u32) & ((1u32 << category) - 1)
        };
        (category, value)
    };
    let (len, code) = table.code_for(category)?;
    writer.write_bits(u32::from(code), len);
    writer.write_bits(value, category);
    Some(())
}
