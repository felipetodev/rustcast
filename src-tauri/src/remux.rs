//! Turns fragmented-MP4 (CMAF) HLS segments into an MPEG transport stream.
//!
//! DLNA TVs play a transport stream as it downloads, but not the fragmented
//! MP4 that newer HLS streams are made of. The video and audio inside are the
//! same (H.264 and AAC), so they are repackaged, not re-encoded.

/// Timestamps are 90 kHz ticks, as in a transport stream.
const TICKS_PER_SECOND: u64 = 90_000;
/// Where the output timeline starts, leaving room for the clock to run behind.
const TIMELINE_START: u64 = 126_000;
/// How far the clock reference runs behind the decoding timestamps.
const CLOCK_LEAD: u64 = 63_000;
/// A gap larger than this between fragments is a splice (an advert, a restarted
/// broadcast...) and is closed up rather than passed on to the TV.
const MAX_GAP: u64 = 10 * TICKS_PER_SECOND;
const TIMESTAMP_MASK: u64 = (1 << 33) - 1;

const PACKET: usize = 188;
const PMT_PID: u16 = 0x1000;
const VIDEO_PID: u16 = 0x100;
const AUDIO_PID: u16 = 0x101;
const STREAM_TYPE_H264: u8 = 0x1b;
const STREAM_TYPE_AAC: u8 = 0x0f;

/// Repackages the segments of one stream, in order.
pub struct Transmuxer {
    tracks: Vec<Track>,
    /// Added to the stream's own timestamps to place them on the output timeline.
    shift: Option<i64>,
    /// Where the output timeline has got to.
    end: u64,
    psi: [u8; 2 * PACKET],
    psi_continuity: u8,
    video_continuity: u8,
    audio_continuity: u8,
}

#[derive(Clone, Debug, PartialEq)]
struct Track {
    id: u32,
    timescale: u32,
    codec: Codec,
    default_duration: u32,
    default_size: u32,
    default_flags: u32,
    /// Decode time the next fragment starts at when it does not say.
    next_decode_time: u64,
}

#[derive(Clone, Debug, PartialEq)]
enum Codec {
    H264 {
        /// Bytes used for the length in front of each NAL unit.
        length_size: usize,
        /// SPS and PPS, ready to be put in front of a key frame.
        parameter_sets: Vec<u8>,
    },
    Aac {
        profile: u8,
        frequency_index: u8,
        channels: u8,
    },
}

struct Sample<'a> {
    track: usize,
    dts: u64,
    pts: u64,
    end: u64,
    data: &'a [u8],
}

impl Transmuxer {
    /// `init` is the initialization section (`EXT-X-MAP`) of the stream.
    pub fn new(init: &[u8]) -> Result<Self, String> {
        let tracks = parse_init(init)?;
        let has = |video: bool| tracks.iter().any(|track| track.codec.is_video() == video);
        Ok(Self {
            psi: program_tables(has(true), has(false)),
            tracks,
            shift: None,
            end: TIMELINE_START,
            psi_continuity: 0,
            video_continuity: 0,
            audio_continuity: 0,
        })
    }

    /// Switches to another initialization section: what follows is a different
    /// recording spliced into the stream, with its own clock.
    pub fn splice(&mut self, init: &[u8]) -> Result<(), String> {
        let tracks = parse_init(init)?;
        let has = |tracks: &[Track], video: bool| tracks.iter().any(|track| track.codec.is_video() == video);
        if has(&tracks, true) != has(&self.tracks, true) || has(&tracks, false) != has(&self.tracks, false) {
            return Err("the spliced stream has different tracks".into());
        }
        self.tracks = tracks;
        self.shift = None;
        Ok(())
    }

    /// Repackages one segment. Returns whole transport stream packets.
    pub fn push(&mut self, segment: &[u8]) -> Vec<u8> {
        let mut samples = Vec::new();
        for (offset, kind, moof) in boxes(segment) {
            if kind != *b"moof" {
                continue;
            }
            for (_, kind, traf) in boxes(moof) {
                if kind == *b"traf" {
                    let _ = self.read_fragment(traf, segment, offset, moof.len() + 8, &mut samples);
                }
            }
        }
        let Some(first) = samples.iter().map(|sample| sample.dts).min() else { return Vec::new() };
        samples.sort_by_key(|sample| sample.dts);

        // Keep the output timeline continuous whatever the stream's own clock does.
        let expected = self.shift.map(|shift| first as i64 + shift);
        let shift = match expected {
            Some(start) if start.abs_diff(self.end as i64) <= MAX_GAP => self.shift.unwrap_or_default(),
            _ => self.end as i64 - first as i64,
        };
        self.shift = Some(shift);
        let place = |time: u64| (time as i64 + shift).max(0) as u64;

        let mut out = Vec::with_capacity(segment.len() + segment.len() / 8);
        self.write_program_tables(&mut out);
        let has_video = self.tracks.iter().any(|track| track.codec.is_video());
        let mut unit = Vec::new();
        for sample in &samples {
            let (dts, pts) = (place(sample.dts), place(sample.pts));
            self.end = self.end.max(place(sample.end));
            unit.clear();
            match &self.tracks[sample.track].codec {
                Codec::H264 { length_size, parameter_sets } => {
                    let key_frame = access_unit(sample.data, *length_size, parameter_sets, &mut unit);
                    if key_frame {
                        self.write_program_tables(&mut out);
                    }
                    let pes = pes_packet(0xe0, pts, Some(dts), &unit);
                    let clock = Some(dts.saturating_sub(CLOCK_LEAD));
                    write_packets(&mut out, VIDEO_PID, &mut self.video_continuity, &pes, clock, key_frame);
                }
                Codec::Aac { profile, frequency_index, channels } => {
                    adts_frame(sample.data, *profile, *frequency_index, *channels, &mut unit);
                    let pes = pes_packet(0xc0, pts, None, &unit);
                    // Without video, the audio carries the clock.
                    let clock = (!has_video).then(|| dts.saturating_sub(CLOCK_LEAD));
                    write_packets(&mut out, AUDIO_PID, &mut self.audio_continuity, &pes, clock, !has_video);
                }
            }
        }
        out
    }

    fn write_program_tables(&mut self, out: &mut Vec<u8>) {
        for table in self.psi.as_chunks::<PACKET>().0 {
            let start = out.len();
            out.extend_from_slice(table);
            out[start + 3] = 0x10 | self.psi_continuity;
        }
        self.psi_continuity = (self.psi_continuity + 1) & 0x0f;
    }

    /// Lists the samples of one track fragment (`traf`).
    fn read_fragment<'a>(
        &mut self,
        traf: &[u8],
        segment: &'a [u8],
        moof_offset: usize,
        moof_size: usize,
        samples: &mut Vec<Sample<'a>>,
    ) -> Option<()> {
        let mut header = Reader(find(traf, b"tfhd")?);
        let flags = header.u32()? & 0x00ff_ffff;
        let track_id = header.u32()?;
        let index = self.tracks.iter().position(|track| track.id == track_id)?;
        let track = &mut self.tracks[index];

        let base_offset = if flags & 0x01 != 0 { header.u64()? as usize } else { moof_offset };
        if flags & 0x02 != 0 {
            header.skip(4)?;
        }
        let default_duration = if flags & 0x08 != 0 { header.u32()? } else { track.default_duration };
        let default_size = if flags & 0x10 != 0 { header.u32()? } else { track.default_size };
        let _default_flags = if flags & 0x20 != 0 { header.u32()? } else { track.default_flags };

        let mut decode_time = match find(traf, b"tfdt") {
            Some(tfdt) => {
                let mut tfdt = Reader(tfdt);
                if tfdt.u32()? >> 24 == 1 {
                    tfdt.u64()?
                } else {
                    u64::from(tfdt.u32()?)
                }
            }
            None => track.next_decode_time,
        };

        let timescale = u128::from(track.timescale);
        let ticks = |time: u64| (u128::from(time) * u128::from(TICKS_PER_SECOND) / timescale) as u64;
        // Sample data follows the fragment header unless a run says otherwise.
        let mut position = moof_offset + moof_size + 8;
        for (_, kind, run) in boxes(traf) {
            if kind != *b"trun" {
                continue;
            }
            let mut run = Reader(run);
            let flags = run.u32()? & 0x00ff_ffff;
            let count = run.u32()?;
            if flags & 0x01 != 0 {
                position = base_offset.checked_add_signed(run.u32()? as i32 as isize)?;
            }
            if flags & 0x04 != 0 {
                run.skip(4)?;
            }
            for _ in 0..count {
                let duration = if flags & 0x100 != 0 { run.u32()? } else { default_duration };
                let size = if flags & 0x200 != 0 { run.u32()? } else { default_size } as usize;
                if flags & 0x400 != 0 {
                    run.skip(4)?;
                }
                let composition_offset = if flags & 0x800 != 0 { i64::from(run.u32()? as i32) } else { 0 };

                let data = segment.get(position..position.checked_add(size)?)?;
                let presentation_time = decode_time.saturating_add_signed(composition_offset);
                let end = decode_time + u64::from(duration);
                samples.push(Sample {
                    track: index,
                    // A sample cannot be shown before it is decoded.
                    dts: ticks(decode_time.min(presentation_time)),
                    pts: ticks(presentation_time),
                    end: ticks(end),
                    data,
                });
                position += size;
                decode_time = end;
            }
        }
        track.next_decode_time = decode_time;
        Some(())
    }
}

impl Codec {
    fn is_video(&self) -> bool {
        matches!(self, Codec::H264 { .. })
    }
}

// ---- Reading MP4 -----------------------------------------------------------

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn bytes(&mut self, count: usize) -> Option<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(count)?;
        self.0 = tail;
        Some(head)
    }

    fn skip(&mut self, count: usize) -> Option<()> {
        self.bytes(count).map(drop)
    }

    fn u8(&mut self) -> Option<u8> {
        self.bytes(1).map(|bytes| bytes[0])
    }

    fn u16(&mut self) -> Option<u16> {
        self.bytes(2).map(|bytes| u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn u32(&mut self) -> Option<u32> {
        self.bytes(4).map(|bytes| u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from(self.u32()?) << 32 | u64::from(self.u32()?))
    }
}

/// The boxes laid end to end in `data`: where each starts, its type and its content.
fn boxes(data: &[u8]) -> impl Iterator<Item = (usize, [u8; 4], &[u8])> {
    let mut offset = 0;
    std::iter::from_fn(move || {
        let rest = data.get(offset..)?;
        let mut reader = Reader(rest);
        let size = reader.u32()? as usize;
        let kind: [u8; 4] = reader.bytes(4)?.try_into().ok()?;
        let (header, size) = match size {
            0 => (8, rest.len()),
            1 => (16, usize::try_from(reader.u64()?).ok()?),
            size => (8, size),
        };
        let content = rest.get(header..size)?;
        let start = offset;
        offset += size;
        Some((start, kind, content))
    })
}

fn find<'a>(data: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    boxes(data).find(|(_, found, _)| found == kind).map(|(_, _, content)| content)
}

fn parse_init(init: &[u8]) -> Result<Vec<Track>, String> {
    let movie = find(init, b"moov").ok_or("not an MP4 initialization section")?;
    let mut tracks = Vec::new();
    for (_, kind, track) in boxes(movie) {
        if kind == *b"trak" {
            tracks.extend(parse_track(track)?);
        }
    }
    // One picture and one sound: a TV would not let the viewer choose anyway.
    let mut seen = [false; 2];
    tracks.retain(|track| !std::mem::replace(&mut seen[usize::from(track.codec.is_video())], true));
    if tracks.is_empty() {
        return Err("no video or audio track".into());
    }

    for (_, kind, defaults) in find(movie, b"mvex").map(boxes).into_iter().flatten() {
        if kind != *b"trex" {
            continue;
        }
        if let Some((track_id, duration, size, flags)) = track_defaults(defaults) {
            for track in tracks.iter_mut().filter(|track| track.id == track_id) {
                (track.default_duration, track.default_size, track.default_flags) = (duration, size, flags);
            }
        }
    }
    Ok(tracks)
}

/// Reads a `trex` box: a track's id and the duration, size and flags its
/// samples have when a fragment does not say.
fn track_defaults(defaults: &[u8]) -> Option<(u32, u32, u32, u32)> {
    let mut defaults = Reader(defaults);
    defaults.skip(4)?;
    let track_id = defaults.u32()?;
    defaults.skip(4)?;
    Some((track_id, defaults.u32()?, defaults.u32()?, defaults.u32()?))
}

/// `Ok(None)` for tracks that are neither video nor audio (subtitles, metadata).
fn parse_track(track: &[u8]) -> Result<Option<Track>, String> {
    let malformed = || "malformed MP4 track".to_owned();

    let mut header = Reader(find(track, b"tkhd").ok_or_else(malformed)?);
    let version = header.u32().ok_or_else(malformed)? >> 24;
    header.skip(if version == 1 { 16 } else { 8 }).ok_or_else(malformed)?;
    let id = header.u32().ok_or_else(malformed)?;

    let media = find(track, b"mdia").ok_or_else(malformed)?;
    let mut media_header = Reader(find(media, b"mdhd").ok_or_else(malformed)?);
    let version = media_header.u32().ok_or_else(malformed)? >> 24;
    media_header.skip(if version == 1 { 16 } else { 8 }).ok_or_else(malformed)?;
    let timescale = media_header.u32().filter(|timescale| *timescale > 0).ok_or_else(malformed)?;

    let handler = find(media, b"hdlr").and_then(|handler| handler.get(8..12)).ok_or_else(malformed)?;
    if handler != b"vide" && handler != b"soun" {
        return Ok(None);
    }

    let descriptions = find(media, b"minf")
        .and_then(|info| find(info, b"stbl"))
        .and_then(|table| find(table, b"stsd"))
        .and_then(|descriptions| descriptions.get(8..))
        .ok_or_else(malformed)?;
    let (_, format, entry) = boxes(descriptions).next().ok_or_else(malformed)?;
    let codec = match &format {
        b"avc1" | b"avc3" => {
            let config = entry.get(78..).and_then(|children| find(children, b"avcC")).ok_or_else(malformed)?;
            h264_config(config).ok_or_else(malformed)?
        }
        b"mp4a" => {
            // The sample entry grew over the years; its version says how long it is.
            let version = entry.get(8..10).map(|version| u16::from_be_bytes([version[0], version[1]]));
            let children = match version.ok_or_else(malformed)? {
                0 => 28,
                1 => 44,
                _ => 64,
            };
            let config = entry.get(children..).and_then(|children| find(children, b"esds")).ok_or_else(malformed)?;
            aac_config(config).ok_or("unsupported AAC audio")?
        }
        b"encv" | b"enca" => return Err("the stream is encrypted".into()),
        other => return Err(format!("unsupported codec {}", String::from_utf8_lossy(other))),
    };
    Ok(Some(Track {
        id,
        timescale,
        codec,
        default_duration: 0,
        default_size: 0,
        default_flags: 0,
        next_decode_time: 0,
    }))
}

/// Reads an `avcC` box: how NAL units are delimited, and the SPS and PPS.
fn h264_config(config: &[u8]) -> Option<Codec> {
    let mut config = Reader(config);
    config.skip(4)?;
    let length_size = usize::from(config.u8()? & 0x03) + 1;
    let mut parameter_sets = Vec::new();
    for mask in [0x1f, 0xff] {
        for _ in 0..config.u8()? & mask {
            let length = usize::from(config.u16()?);
            parameter_sets.extend_from_slice(&[0, 0, 0, 1]);
            parameter_sets.extend_from_slice(config.bytes(length)?);
        }
    }
    Some(Codec::H264 { length_size, parameter_sets })
}

/// Reads an `esds` box down to the AAC settings an ADTS header needs.
fn aac_config(config: &[u8]) -> Option<Codec> {
    fn descriptor<'a>(reader: &mut Reader<'a>) -> Option<(u8, Reader<'a>)> {
        let tag = reader.u8()?;
        let mut length = 0usize;
        for _ in 0..4 {
            let byte = reader.u8()?;
            length = length << 7 | usize::from(byte & 0x7f);
            if byte & 0x80 == 0 {
                break;
            }
        }
        Some((tag, Reader(reader.bytes(length.min(reader.0.len()))?)))
    }

    let mut config = Reader(config.get(4..)?);
    let (0x03, mut stream) = descriptor(&mut config)? else { return None };
    stream.skip(2)?;
    let flags = stream.u8()?;
    if flags & 0x80 != 0 {
        stream.skip(2)?;
    }
    if flags & 0x40 != 0 {
        let length = usize::from(stream.u8()?);
        stream.skip(length)?;
    }
    if flags & 0x20 != 0 {
        stream.skip(2)?;
    }
    let (0x04, mut decoder) = descriptor(&mut stream)? else { return None };
    decoder.skip(13)?;
    let (0x05, specific) = descriptor(&mut decoder)? else { return None };

    // AudioSpecificConfig is packed bit by bit.
    let mut bits = specific.0.iter().flat_map(|byte| (0..8).rev().map(move |bit| u32::from(byte >> bit & 1)));
    let mut take = |count: usize| (0..count).try_fold(0u32, |value, _| Some(value << 1 | bits.next()?));
    let mut object_type = take(5)?;
    let frequency_index = take(4)?;
    if frequency_index == 15 {
        take(24)?;
    }
    let channels = take(4)?;
    // HE-AAC is announced as a wrapper around plain AAC, which is what ADTS describes.
    if object_type == 5 || object_type == 29 {
        if take(4)? == 15 {
            take(24)?;
        }
        object_type = take(5)?;
    }
    let supported = (1..=4).contains(&object_type) && frequency_index <= 12 && (1..=7).contains(&channels);
    supported.then(|| Codec::Aac {
        profile: object_type as u8 - 1,
        frequency_index: frequency_index as u8,
        channels: channels as u8,
    })
}

// ---- Writing the transport stream ------------------------------------------

/// Rewrites a video sample (NAL units behind their lengths) the way a transport
/// stream carries it: behind start codes, opened by an access unit delimiter,
/// with the SPS and PPS in front of key frames. Returns whether it is a key frame.
fn access_unit(sample: &[u8], length_size: usize, parameter_sets: &[u8], out: &mut Vec<u8>) -> bool {
    let mut units = Vec::new();
    let mut reader = Reader(sample);
    while let Some(length) = reader.bytes(length_size) {
        let length = length.iter().fold(0usize, |length, byte| length << 8 | usize::from(*byte));
        let Some(unit) = reader.bytes(length) else { break };
        if !unit.is_empty() {
            units.push(unit);
        }
    }
    let kind = |unit: &[u8]| unit[0] & 0x1f;
    let key_frame = units.iter().any(|unit| kind(unit) == 5);
    let has_parameter_sets = units.iter().any(|unit| kind(unit) == 7);

    out.extend_from_slice(&[0, 0, 0, 1, 0x09, 0xf0]);
    if key_frame && !has_parameter_sets {
        out.extend_from_slice(parameter_sets);
    }
    for unit in units.iter().filter(|unit| kind(unit) != 9) {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(unit);
    }
    key_frame
}

/// Puts the ADTS header a transport stream expects in front of an AAC frame.
fn adts_frame(frame: &[u8], profile: u8, frequency_index: u8, channels: u8, out: &mut Vec<u8>) {
    let length = frame.len() + 7;
    out.extend_from_slice(&[
        0xff,
        0xf1,
        profile << 6 | frequency_index << 2 | channels >> 2,
        (channels & 0x03) << 6 | (length >> 11) as u8 & 0x03,
        (length >> 3) as u8,
        ((length & 0x07) as u8) << 5 | 0x1f,
        0xfc,
    ]);
    out.extend_from_slice(frame);
}

fn timestamp(marker: u8, time: u64) -> [u8; 5] {
    let time = time & TIMESTAMP_MASK;
    [
        marker << 4 | ((time >> 30) as u8 & 0x07) << 1 | 1,
        (time >> 22) as u8,
        ((time >> 15) as u8 & 0x7f) << 1 | 1,
        (time >> 7) as u8,
        (time as u8 & 0x7f) << 1 | 1,
    ]
}

fn pes_packet(stream_id: u8, pts: u64, dts: Option<u64>, payload: &[u8]) -> Vec<u8> {
    let dts = dts.filter(|dts| *dts != pts);
    let header_length: usize = if dts.is_some() { 10 } else { 5 };
    // Video packets may be longer than the length field can say: 0 means "until the next one".
    let length = u16::try_from(3 + header_length + payload.len()).ok().filter(|_| stream_id != 0xe0).unwrap_or(0);

    let mut packet = Vec::with_capacity(payload.len() + 19);
    packet.extend_from_slice(&[0, 0, 1, stream_id]);
    packet.extend_from_slice(&length.to_be_bytes());
    packet.extend_from_slice(&[0x84, if dts.is_some() { 0xc0 } else { 0x80 }, header_length as u8]);
    match dts {
        Some(dts) => {
            packet.extend_from_slice(&timestamp(0b0011, pts));
            packet.extend_from_slice(&timestamp(0b0001, dts));
        }
        None => packet.extend_from_slice(&timestamp(0b0010, pts)),
    }
    packet.extend_from_slice(payload);
    packet
}

/// Splits `payload` (one PES packet) into transport stream packets. The first
/// one carries the clock reference, if given, and marks key frames.
fn write_packets(
    out: &mut Vec<u8>,
    pid: u16,
    continuity: &mut u8,
    payload: &[u8],
    clock: Option<u64>,
    random_access: bool,
) {
    let mut rest = payload;
    let mut first = true;
    while !rest.is_empty() {
        // What the adaptation field has to say, besides padding the packet out.
        let mut adaptation = Vec::new();
        if first && (clock.is_some() || random_access) {
            adaptation.push(if random_access { 0x40 } else { 0 } | if clock.is_some() { 0x10 } else { 0 });
            if let Some(clock) = clock {
                let base = clock & TIMESTAMP_MASK;
                adaptation.extend_from_slice(&[
                    (base >> 25) as u8,
                    (base >> 17) as u8,
                    (base >> 9) as u8,
                    (base >> 1) as u8,
                    ((base & 1) as u8) << 7 | 0x7e,
                    0,
                ]);
            }
        }
        let mut room = PACKET - 4 - if adaptation.is_empty() { 0 } else { adaptation.len() + 1 };
        let has_adaptation = !adaptation.is_empty() || rest.len() < room;
        if rest.len() < room {
            // The field's length byte is itself one byte of padding.
            let mut padding = room - rest.len() - usize::from(adaptation.is_empty());
            if adaptation.is_empty() && padding > 0 {
                adaptation.push(0);
                padding -= 1;
            }
            adaptation.resize(adaptation.len() + padding, 0xff);
            room = rest.len();
        }

        out.push(0x47);
        out.push(if first { 0x40 } else { 0 } | (pid >> 8) as u8);
        out.push(pid as u8);
        out.push(if has_adaptation { 0x30 } else { 0x10 } | *continuity);
        if has_adaptation {
            out.push(adaptation.len() as u8);
            out.extend_from_slice(&adaptation);
        }
        let (chunk, tail) = rest.split_at(room);
        out.extend_from_slice(chunk);
        rest = tail;
        first = false;
        *continuity = (*continuity + 1) & 0x0f;
    }
}

/// The two tables that tell a player what the stream contains (PAT and PMT),
/// each in a packet of its own.
fn program_tables(video: bool, audio: bool) -> [u8; 2 * PACKET] {
    let pat = [0x00, 0x01, 0xc1, 0x00, 0x00, 0x00, 0x01, 0xe0 | (PMT_PID >> 8) as u8, PMT_PID as u8];

    let clock_pid = if video { VIDEO_PID } else { AUDIO_PID };
    let mut pmt = vec![0x00, 0x01, 0xc1, 0x00, 0x00, 0xe0 | (clock_pid >> 8) as u8, clock_pid as u8, 0xf0, 0x00];
    for (present, stream_type, pid) in [(video, STREAM_TYPE_H264, VIDEO_PID), (audio, STREAM_TYPE_AAC, AUDIO_PID)] {
        if present {
            pmt.extend_from_slice(&[stream_type, 0xe0 | (pid >> 8) as u8, pid as u8, 0xf0, 0x00]);
        }
    }

    let mut packets = [0xff; 2 * PACKET];
    for (packet, (pid, table_id, body)) in
        packets.as_chunks_mut::<PACKET>().0.iter_mut().zip([(0u16, 0x00u8, &pat[..]), (PMT_PID, 0x02, &pmt[..])])
    {
        let length = body.len() + 4;
        let mut section = vec![table_id, 0xb0 | (length >> 8) as u8, length as u8];
        section.extend_from_slice(body);
        section.extend_from_slice(&crc32(&section).to_be_bytes());

        packet[..5].copy_from_slice(&[0x47, 0x40 | (pid >> 8) as u8, pid as u8, 0x10, 0x00]);
        packet[5..5 + section.len()].copy_from_slice(&section);
    }
    packets
}

/// CRC-32/MPEG-2, the checksum of transport stream tables.
fn crc32(data: &[u8]) -> u32 {
    data.iter().fold(0xffff_ffff, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte) << 24, |crc, _| {
            if crc & 0x8000_0000 != 0 {
                crc << 1 ^ 0x04c1_1db7
            } else {
                crc << 1
            }
        })
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn boxed(kind: &[u8; 4], content: &[u8]) -> Vec<u8> {
        let mut out = ((content.len() + 8) as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(content);
        out
    }

    fn concat(parts: &[&[u8]]) -> Vec<u8> {
        parts.concat()
    }

    const SPS: &[u8] = &[0x67, 0x4d, 0x40, 0x2a, 0x01];
    const PPS: &[u8] = &[0x68, 0xee, 0x3c, 0x80];

    /// A track box (`trak`) with the given id, timescale, handler and sample description.
    fn track(id: u32, timescale: u32, handler: &[u8; 4], description: &[u8]) -> Vec<u8> {
        let header = concat(&[&[0; 12], &id.to_be_bytes()]);
        let media_header = concat(&[&[0; 12], &timescale.to_be_bytes(), &[0; 8]]);
        let handler = concat(&[&[0; 8], handler, &[0; 12]]);
        let descriptions = concat(&[&[0, 0, 0, 0, 0, 0, 0, 1], description]);
        let table = boxed(b"stbl", &boxed(b"stsd", &descriptions));
        let media = concat(&[&boxed(b"mdhd", &media_header), &boxed(b"hdlr", &handler), &boxed(b"minf", &table)]);
        boxed(b"trak", &concat(&[&boxed(b"tkhd", &header), &boxed(b"mdia", &media)]))
    }

    /// An initialization section with H.264 video (track 1) and stereo 48 kHz AAC (track 2).
    pub(crate) fn init() -> Vec<u8> {
        let avcc = concat(&[
            &[1, 0x4d, 0x40, 0x2a, 0xff, 0xe1],
            &(SPS.len() as u16).to_be_bytes(),
            SPS,
            &[1],
            &(PPS.len() as u16).to_be_bytes(),
            PPS,
        ]);
        let video = boxed(b"avc1", &concat(&[&[0; 78], &boxed(b"avcC", &avcc)]));

        // AudioSpecificConfig: AAC-LC (2), 48 kHz (index 3), 2 channels.
        let specific = [0x05, 2, 0x11, 0x90];
        let decoder = concat(&[&[0x04, 13 + 4, 0x40, 0x15], &[0; 11], &specific]);
        let stream = concat(&[&[0x03, 3 + decoder.len() as u8, 0, 2, 0], &decoder]);
        let audio = boxed(b"mp4a", &concat(&[&[0; 28], &boxed(b"esds", &concat(&[&[0; 4], &stream]))]));

        let extends = |id: u32| boxed(b"trex", &concat(&[&[0; 4], &id.to_be_bytes(), &[0, 0, 0, 1], &[0; 12]]));
        let movie = concat(&[
            &track(1, 90_000, b"vide", &video),
            &track(2, 48_000, b"soun", &audio),
            &boxed(b"mvex", &concat(&[&extends(1), &extends(2)])),
        ]);
        concat(&[&boxed(b"ftyp", b"isom"), &boxed(b"moov", &movie)])
    }

    /// One fragment (`moof` + `mdat`) of `track`, starting at `decode_time`.
    pub(crate) fn fragment(track: u32, decode_time: u64, duration: u32, samples: &[&[u8]]) -> Vec<u8> {
        let sizes: Vec<u8> = samples.iter().flat_map(|sample| (sample.len() as u32).to_be_bytes()).collect();
        let build = |data_offset: u32| {
            let header = concat(&[&[0, 0x02, 0, 0x08], &track.to_be_bytes(), &duration.to_be_bytes()]);
            let time = concat(&[&[1, 0, 0, 0], &decode_time.to_be_bytes()]);
            let run = concat(&[
                &[0, 0, 0x02, 0x01],
                &(samples.len() as u32).to_be_bytes(),
                &data_offset.to_be_bytes(),
                &sizes,
            ]);
            boxed(
                b"moof",
                &boxed(b"traf", &concat(&[&boxed(b"tfhd", &header), &boxed(b"tfdt", &time), &boxed(b"trun", &run)])),
            )
        };
        let data_offset = build(0).len() as u32 + 8;
        concat(&[&build(data_offset), &boxed(b"mdat", &samples.concat())])
    }

    pub(crate) fn nal_units(units: &[&[u8]]) -> Vec<u8> {
        units.iter().flat_map(|unit| concat(&[&(unit.len() as u32).to_be_bytes(), unit])).collect()
    }

    /// Presentation time, decoding time when it differs, and content.
    type PesPacket = (u64, Option<u64>, Vec<u8>);

    /// What a player would get out of the transport stream: for each PID, the
    /// PES packets found on it (timestamps and payload), and the clock references.
    #[derive(Default)]
    struct Demuxed {
        packets: std::collections::BTreeMap<u16, Vec<PesPacket>>,
        clocks: Vec<u64>,
        key_frames: usize,
    }

    fn read_timestamp(bytes: &[u8]) -> u64 {
        u64::from(bytes[0] >> 1 & 0x07) << 30
            | u64::from(bytes[1]) << 22
            | u64::from(bytes[2] >> 1) << 15
            | u64::from(bytes[3]) << 7
            | u64::from(bytes[4] >> 1)
    }

    fn demux(stream: &[u8]) -> Demuxed {
        assert_eq!(stream.len() % PACKET, 0, "whole packets only");
        let mut demuxed = Demuxed::default();
        let mut continuity = std::collections::HashMap::new();
        for packet in stream.as_chunks::<PACKET>().0 {
            assert_eq!(packet[0], 0x47);
            let pid = u16::from(packet[1] & 0x1f) << 8 | u16::from(packet[2]);
            let expected = continuity.entry(pid).or_insert(packet[3] & 0x0f);
            assert_eq!(packet[3] & 0x0f, *expected, "continuity of PID {pid:#x}");
            *expected = (*expected + 1) & 0x0f;

            let mut payload = &packet[4..];
            if packet[3] & 0x20 != 0 {
                let length = usize::from(payload[0]);
                if length > 0 {
                    let flags = payload[1];
                    demuxed.key_frames += usize::from(flags & 0x40 != 0);
                    if flags & 0x10 != 0 {
                        let base = &payload[2..7];
                        demuxed.clocks.push(
                            u64::from(base[0]) << 25
                                | u64::from(base[1]) << 17
                                | u64::from(base[2]) << 9
                                | u64::from(base[3]) << 1
                                | u64::from(base[4] >> 7),
                        );
                    }
                }
                payload = &payload[1 + length..];
            }
            if pid == 0 || pid == PMT_PID {
                continue;
            }
            let packets = demuxed.packets.entry(pid).or_default();
            if packet[1] & 0x40 != 0 {
                assert_eq!(payload[..3], [0, 0, 1]);
                let header_length = usize::from(payload[8]);
                let pts = read_timestamp(&payload[9..14]);
                let dts = (payload[7] & 0x40 != 0).then(|| read_timestamp(&payload[14..19]));
                packets.push((pts, dts, payload[9 + header_length..].to_vec()));
            } else {
                packets.last_mut().expect("a packet start first").2.extend_from_slice(payload);
            }
        }
        demuxed
    }

    #[test]
    fn reads_the_tracks_of_an_initialization_section() {
        let transmuxer = Transmuxer::new(&init()).unwrap();
        let codecs: Vec<&Codec> = transmuxer.tracks.iter().map(|track| &track.codec).collect();
        assert_eq!(
            codecs,
            [
                &Codec::H264 { length_size: 4, parameter_sets: concat(&[&[0, 0, 0, 1], SPS, &[0, 0, 0, 1], PPS]) },
                &Codec::Aac { profile: 1, frequency_index: 3, channels: 2 },
            ]
        );
        assert_eq!(transmuxer.tracks[1].timescale, 48_000);
    }

    #[test]
    fn refuses_what_it_cannot_repackage() {
        assert!(Transmuxer::new(b"not an mp4").is_err());
        let hevc = boxed(b"moov", &track(1, 90_000, b"vide", &boxed(b"hvc1", &[0; 100])));
        assert_eq!(Transmuxer::new(&hevc).err().unwrap(), "unsupported codec hvc1");
    }

    #[test]
    fn repackages_video_and_audio_samples() {
        let mut transmuxer = Transmuxer::new(&init()).unwrap();
        let key_frame = nal_units(&[&[0x65, 1, 2, 3], &[0x06, 9]]);
        let big_frame = nal_units(&[&[0x41; 700]]);
        let aac = [0xaa; 300];
        let segment = concat(&[
            &boxed(b"styp", b"msdh"),
            &fragment(1, 900_000, 3000, &[&key_frame, &big_frame]),
            &fragment(2, 480_000, 1024, &[&aac, &aac]),
        ]);

        let demuxed = demux(&transmuxer.push(&segment));
        let video = &demuxed.packets[&VIDEO_PID];
        let audio = &demuxed.packets[&AUDIO_PID];

        // The stream's clock (10 s in) is moved to the start of the output timeline.
        assert_eq!(video.iter().map(|packet| packet.0).collect::<Vec<_>>(), [TIMELINE_START, TIMELINE_START + 3000]);
        assert_eq!(audio.iter().map(|packet| packet.0).collect::<Vec<_>>(), [TIMELINE_START, TIMELINE_START + 1920]);
        assert_eq!(demuxed.clocks, [TIMELINE_START - CLOCK_LEAD, TIMELINE_START + 3000 - CLOCK_LEAD]);
        assert_eq!(demuxed.key_frames, 1);

        let start = [0, 0, 0, 1];
        assert_eq!(
            video[0].2,
            concat(&[&start, &[0x09, 0xf0], &start, SPS, &start, PPS, &start, &[0x65, 1, 2, 3], &start, &[0x06, 9]])
        );
        assert_eq!(video[1].2, concat(&[&start, &[0x09, 0xf0], &start, &[0x41; 700]]));
        // ADTS: AAC-LC, 48 kHz, stereo, 307 bytes with the header.
        assert_eq!(audio[0].2[..7], [0xff, 0xf1, 0x4c, 0x80, 0x26, 0x7f, 0xfc]);
        assert_eq!(audio[0].2[7..], aac);
    }

    #[test]
    fn keeps_the_timeline_continuous_across_splices() {
        let mut transmuxer = Transmuxer::new(&init()).unwrap();
        let frame = nal_units(&[&[0x65, 1]]);
        let first_pts = |stream: &[u8]| demux(stream).packets[&VIDEO_PID][0].0;

        assert_eq!(first_pts(&transmuxer.push(&fragment(1, 900_000, 3000, &[&frame, &frame]))), TIMELINE_START);
        // The next segment simply carries on...
        assert_eq!(first_pts(&transmuxer.push(&fragment(1, 906_000, 3000, &[&frame]))), TIMELINE_START + 6000);
        // ...a jump of an hour is closed up...
        let jump = transmuxer.push(&fragment(1, 900_000 + 3600 * 90_000, 3000, &[&frame]));
        assert_eq!(first_pts(&jump), TIMELINE_START + 9000);
        // ...and so is a recording spliced in with a clock of its own.
        transmuxer.splice(&init()).unwrap();
        assert_eq!(first_pts(&transmuxer.push(&fragment(1, 0, 3000, &[&frame]))), TIMELINE_START + 12_000);
    }

    #[test]
    fn describes_the_programme_in_valid_tables() {
        let tables = program_tables(true, true);
        for packet in tables.as_chunks::<PACKET>().0 {
            let length = usize::from(packet[6] & 0x0f) << 8 | usize::from(packet[7]);
            // A section's checksum is chosen so that the whole section sums to zero.
            assert_eq!(crc32(&packet[5..8 + length]), 0);
        }
        assert_eq!(crc32(b"123456789"), 0x0376_e6e7);
    }

    /// Converts a real recording for inspection with other tools:
    /// `RUSTCAST_TEST_FMP4=file.mp4 cargo test remux_file -- --ignored` writes `file.mp4.ts`.
    /// The file is an initialization section followed by segments.
    #[test]
    #[ignore = "needs a recording"]
    fn remux_file() {
        let path = std::env::var("RUSTCAST_TEST_FMP4").expect("RUSTCAST_TEST_FMP4");
        let recording = std::fs::read(&path).unwrap();
        let mut transmuxer = Transmuxer::new(&recording).unwrap();
        let stream = transmuxer.push(&recording);
        assert!(!stream.is_empty());
        std::fs::write(format!("{path}.ts"), stream).unwrap();
    }
}
