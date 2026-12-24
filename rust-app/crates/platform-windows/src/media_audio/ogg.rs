//! Puts the sound of an Ogg file into a WebM container.
//!
//! Windows decodes Opus and Vorbis but opens them only from WebM. Ogg is what
//! messengers use for voice messages. The sound itself is copied unchanged.

const CLUSTER_MS: u64 = 5_000;
const OPUS_RATE: u64 = 48_000;

enum Codec {
    Opus,
    Vorbis { rate: u64 },
}

struct Packet<'data> {
    /// Usually one piece. A packet may continue on the next page.
    pieces: Vec<&'data [u8]>,
    /// Samples up to the end of the page on which the packet ends.
    page_end: Option<u64>,
}

impl Packet<'_> {
    fn bytes(&self) -> Vec<u8> {
        self.pieces.concat()
    }
}

/// `None` when this is not an Ogg file with Opus or Vorbis sound.
pub(super) fn to_webm(data: &[u8]) -> Option<Vec<u8>> {
    let (serial, codec) = sound_stream(data)?;
    let packets = packets(data, serial);
    let headers = match codec {
        Codec::Opus => 2,
        Codec::Vorbis { .. } => 3,
    };
    if packets.len() <= headers {
        return None;
    }
    let first = packets[0].bytes();
    let (codec_id, private, channels, rate) = match codec {
        Codec::Opus => ("A_OPUS", first.clone(), *first.get(9)?, OPUS_RATE),
        Codec::Vorbis { rate } => {
            let second = packets[1].bytes();
            let mut private = vec![2];
            for length in [first.len(), second.len()] {
                private.extend(std::iter::repeat_n(255, length / 255));
                private.push((length % 255) as u8);
            }
            private.extend(&first);
            private.extend(second);
            private.extend(packets[2].bytes());
            ("A_VORBIS", private, *first.get(11)?, rate)
        }
    };

    let mut clusters = Vec::new();
    let mut cluster = Vec::new();
    let mut cluster_start = 0;
    let mut position = 0_u64;
    let mut index = headers;
    while index < packets.len() {
        // Vorbis names no duration in its packets, only the end of each page.
        // The packets of a page share its time evenly.
        let on_page = packets[index..]
            .iter()
            .position(|packet| packet.page_end.is_some())
            .map_or(packets.len() - index, |last| last + 1);
        let page = &packets[index..index + on_page];
        let page_end = page.last().and_then(|packet| packet.page_end);
        let start = position;
        for (place, packet) in page.iter().enumerate() {
            let bytes = packet.bytes();
            let time = match codec {
                Codec::Opus => {
                    let time = position;
                    position += opus_samples(&bytes);
                    time
                }
                Codec::Vorbis { .. } => {
                    let end = page_end.unwrap_or(start).max(start);
                    start + (end - start) * place as u64 / on_page as u64
                }
            };
            let time = time * 1_000 / rate.max(1);
            if time - cluster_start >= CLUSTER_MS || (cluster.is_empty() && clusters.is_empty()) {
                if !cluster.is_empty() {
                    element(&mut clusters, 0x1F43_B675, &cluster);
                }
                cluster = Vec::new();
                cluster_start = time;
                element(&mut cluster, 0xE7, &time.to_be_bytes());
            }
            // Track 1, time within the cluster, "key frame".
            let mut block = vec![0x81];
            block.extend(((time - cluster_start) as i16).to_be_bytes());
            block.push(0x80);
            block.extend(bytes);
            element(&mut cluster, 0xA3, &block);
        }
        if let Codec::Vorbis { .. } = codec {
            position = page_end.unwrap_or(start).max(start);
        }
        index += on_page;
    }
    element(&mut clusters, 0x1F43_B675, &cluster);

    let mut info = Vec::new();
    element(&mut info, 0x2A_D7B1, &1_000_000_u32.to_be_bytes());
    element(
        &mut info,
        0x4489,
        &(position as f64 * 1_000.0 / rate.max(1) as f64).to_be_bytes(),
    );
    element(&mut info, 0x4D80, b"SayFlex");
    element(&mut info, 0x5741, b"SayFlex");

    let mut sound = Vec::new();
    element(&mut sound, 0xB5, &(rate as f64).to_be_bytes());
    element(&mut sound, 0x9F, &[channels]);
    let mut track = Vec::new();
    element(&mut track, 0xD7, &[1]);
    element(&mut track, 0x73C5, &[1]);
    element(&mut track, 0x83, &[2]);
    element(&mut track, 0x86, codec_id.as_bytes());
    if let Codec::Opus = codec {
        let skipped = u64::from(u16::from_le_bytes([*first.get(10)?, *first.get(11)?]));
        element(
            &mut track,
            0x56AA,
            &(skipped * 1_000_000_000 / OPUS_RATE).to_be_bytes(),
        );
        element(&mut track, 0x56BB, &80_000_000_u32.to_be_bytes());
    }
    element(&mut track, 0x63A2, &private);
    element(&mut track, 0xE1, &sound);
    let mut tracks = Vec::new();
    element(&mut tracks, 0xAE, &track);

    let mut header = Vec::new();
    element(&mut header, 0x4286, &[1]);
    element(&mut header, 0x42F7, &[1]);
    element(&mut header, 0x42F2, &[4]);
    element(&mut header, 0x42F3, &[8]);
    element(&mut header, 0x4282, b"webm");
    element(&mut header, 0x4287, &[4]);
    element(&mut header, 0x4285, &[2]);

    let mut segment = Vec::with_capacity(clusters.len() + 512);
    element(&mut segment, 0x1549_A966, &info);
    element(&mut segment, 0x1654_AE6B, &tracks);
    segment.extend(clusters);
    let mut file = Vec::with_capacity(segment.len() + 64);
    element(&mut file, 0x1A45_DFA3, &header);
    element(&mut file, 0x1853_8067, &segment);
    Some(file)
}

/// One EBML element: its number, its length, its content.
fn element(output: &mut Vec<u8>, id: u32, content: &[u8]) {
    let id = id.to_be_bytes();
    let start = id.iter().position(|byte| *byte != 0).unwrap_or(3);
    output.extend(&id[start..]);
    output.extend((content.len() as u64 | 1 << 56).to_be_bytes());
    output.extend(content);
}

struct Page<'data> {
    continues: bool,
    end_position: Option<u64>,
    serial: u32,
    lacing: &'data [u8],
    body: &'data [u8],
}

fn pages(data: &[u8]) -> impl Iterator<Item = Page<'_>> {
    let mut offset = 0;
    std::iter::from_fn(move || {
        let header = data.get(offset..offset + 27)?;
        if &header[..4] != b"OggS" {
            return None;
        }
        let number = |range: std::ops::Range<usize>| {
            header[range]
                .iter()
                .rev()
                .fold(0_u64, |value, byte| value << 8 | u64::from(*byte))
        };
        let body_start = offset + 27 + usize::from(header[26]);
        let lacing = data.get(offset + 27..body_start)?;
        let length: usize = lacing.iter().copied().map(usize::from).sum();
        // The last page of a message that was cut off is left out.
        let body = data.get(body_start..body_start + length)?;
        offset = body_start + length;
        Some(Page {
            continues: header[5] & 1 != 0,
            end_position: Some(number(6..14)).filter(|position| *position != u64::MAX),
            serial: number(14..18) as u32,
            lacing,
            body,
        })
    })
}

fn sound_stream(data: &[u8]) -> Option<(u32, Codec)> {
    pages(data).find_map(|page| {
        if page.body.starts_with(b"OpusHead") {
            return Some((page.serial, Codec::Opus));
        }
        if page.body.starts_with(b"\x01vorbis") {
            let rate = page.body.get(12..16)?;
            let rate = u32::from_le_bytes([rate[0], rate[1], rate[2], rate[3]]);
            return Some((
                page.serial,
                Codec::Vorbis {
                    rate: u64::from(rate),
                },
            ));
        }
        None
    })
}

fn packets(data: &[u8], serial: u32) -> Vec<Packet<'_>> {
    let mut packets: Vec<Packet<'_>> = Vec::new();
    let mut unfinished: Option<Packet<'_>> = None;
    for page in pages(data).filter(|page| page.serial == serial) {
        if !page.continues {
            unfinished = None;
        }
        let mut start = 0;
        let mut end = 0;
        let mut completed = None;
        for &lace in page.lacing {
            end += usize::from(lace);
            if lace == 255 {
                continue;
            }
            let mut packet = unfinished.take().unwrap_or(Packet {
                pieces: Vec::new(),
                page_end: None,
            });
            packet.pieces.push(&page.body[start..end]);
            packets.push(packet);
            completed = Some(packets.len() - 1);
            start = end;
        }
        if let Some(last) = completed {
            packets[last].page_end = page.end_position;
        }
        if start < end {
            unfinished
                .get_or_insert(Packet {
                    pieces: Vec::new(),
                    page_end: None,
                })
                .pieces
                .push(&page.body[start..end]);
        }
    }
    packets
}

/// Samples at 48 kHz in one Opus packet (RFC 6716, section 3.1).
fn opus_samples(packet: &[u8]) -> u64 {
    let Some(&kind) = packet.first() else {
        return 0;
    };
    let configuration = kind >> 3;
    let frame = match configuration {
        0..=11 => [480, 960, 1_920, 2_880][usize::from(configuration % 4)],
        12..=15 => [480, 960][usize::from(configuration % 2)],
        _ => [120, 240, 480, 960][usize::from(configuration % 4)],
    };
    let frames = match kind & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => packet.get(1).map_or(0, |count| u64::from(count & 63)),
    };
    frame * frames
}

#[cfg(test)]
mod tests {
    use super::{opus_samples, packets, to_webm};

    fn page(flags: u8, end: u64, lacing: &[u8], body: &[u8]) -> Vec<u8> {
        let mut page = b"OggS\0".to_vec();
        page.push(flags);
        page.extend(end.to_le_bytes());
        page.extend(7_u32.to_le_bytes());
        page.extend([0; 8]);
        page.push(lacing.len() as u8);
        page.extend(lacing);
        page.extend(body);
        page
    }

    #[test]
    fn a_packet_that_continues_on_the_next_page_is_joined() {
        let mut file = page(2, 0, &[8], b"OpusHead");
        file.extend(page(0, 960, &[3, 255], &[1; 258]));
        file.extend(page(1, 1_920, &[4, 2], &[2; 6]));
        let packets = packets(&file, 7);
        let lengths: Vec<_> = packets.iter().map(|packet| packet.bytes().len()).collect();
        assert_eq!(lengths, [8, 3, 259, 2]);
        assert_eq!(packets[1].page_end, Some(960));
        assert_eq!(packets[2].page_end, None);
        assert_eq!(packets[3].page_end, Some(1_920));
    }

    #[test]
    fn opus_packets_name_their_own_length() {
        // SILK 20 ms, one frame. CELT 20 ms, two frames. Three frames of 60 ms.
        assert_eq!(opus_samples(&[1 << 3]), 960);
        assert_eq!(opus_samples(&[31 << 3 | 1]), 1_920);
        assert_eq!(opus_samples(&[3 << 3 | 3, 3]), 8_640);
        assert_eq!(opus_samples(&[]), 0);
    }

    #[test]
    fn other_files_and_cut_files_are_left_alone() {
        assert!(to_webm(b"RIFF").is_none());
        assert!(to_webm(b"").is_none());
        assert!(to_webm(&page(2, 0, &[8], b"OpusHead")).is_none());
        let mut cut = page(2, 0, &[19], b"OpusHead\x01\x01\x38\x01\x80\xbb\0\0\0\0\0");
        cut.extend(page(0, 0, &[8], b"OpusTags"));
        cut.extend(page(0, 960, &[1], &[1 << 3]));
        let whole = to_webm(&cut).unwrap();
        cut.extend(&page(0, 1_920, &[200], &[0; 200])[..60]);
        assert_eq!(to_webm(&cut).unwrap(), whole);
    }
}
