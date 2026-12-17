//! Native MPEG-TS remuxer for separate video and audio HLS/DASH tracks.
//!
//! When `ffmpeg` is unavailable, a stream with separate audio cannot simply
//! download the video track: that silently drops the audio. This module parses
//! the concatenated TS tracks, chooses one elementary stream per track,
//! rewrites PIDs and timestamps, interleaves PES units by decode time, and
//! writes a single MPEG-TS file with its own PAT/PMT and PCR. It never
//! transcodes; it only remuxes packets that are already MPEG-TS.

use std::{
    collections::VecDeque,
    fs::{self, File},
    io::{self, BufReader, Read, Write},
    path::Path,
};

use crate::{MediaError, storage::sync_directory};

const TS_PACKET: usize = 188;
const SYNC_BYTE: u8 = 0x47;
const TS_MOD: i64 = 1_i64 << 33;
const HALF_TS_MOD: i64 = 1_i64 << 32;
const TIMESCALE_90K: i64 = 90_000;
const DISCONTINUITY_THRESHOLD: i64 = TIMESCALE_90K / 2;

const PID_PAT: u16 = 0x0000;
const OUTPUT_VIDEO_PID: u16 = 0x0100;
const OUTPUT_AUDIO_PID: u16 = 0x0101;
const OUTPUT_PMT_PID: u16 = 0x1000;

const DEFAULT_VIDEO_TYPE: u8 = 0x1B;
const DEFAULT_AUDIO_TYPE: u8 = 0x0F;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Video,
    Audio,
}

impl Role {
    fn matches(self, stream_type: u8) -> bool {
        match self {
            Self::Video => matches!(stream_type, 0x01 | 0x02 | 0x10 | 0x1B | 0x24 | 0x42 | 0xEA),
            Self::Audio => matches!(
                stream_type,
                0x03 | 0x04 | 0x0F | 0x11 | 0x81 | 0x83 | 0x84 | 0x87
            ),
        }
    }

    fn default_type(self) -> u8 {
        match self {
            Self::Video => DEFAULT_VIDEO_TYPE,
            Self::Audio => DEFAULT_AUDIO_TYPE,
        }
    }

    fn output_pid(self) -> u16 {
        match self {
            Self::Video => OUTPUT_VIDEO_PID,
            Self::Audio => OUTPUT_AUDIO_PID,
        }
    }
}

#[derive(Debug, Clone)]
struct StreamInfo {
    pid: u16,
    stream_type: u8,
    descriptors: Vec<u8>,
}

#[derive(Debug, Clone)]
struct TrackInfo {
    pid: u16,
    stream_type: u8,
    descriptors: Vec<u8>,
    role: Role,
}

#[derive(Debug, Clone, Copy)]
struct Clock {
    wrap_base: i64,
    discontinuity_offset: i64,
    last_raw: Option<u64>,
    last_value: Option<i64>,
}

impl Clock {
    fn new() -> Self {
        Self {
            wrap_base: 0,
            discontinuity_offset: 0,
            last_raw: None,
            last_value: None,
        }
    }

    fn normalize(&mut self, raw: u64) -> i64 {
        let raw = raw & ((1_u64 << 33) - 1);
        if let Some(last_raw) = self.last_raw {
            let diff = raw as i64 - last_raw as i64;
            if diff < -HALF_TS_MOD {
                self.wrap_base = self.wrap_base.saturating_add(TS_MOD);
            } else if diff > HALF_TS_MOD {
                self.wrap_base = self.wrap_base.saturating_sub(TS_MOD);
            }
        }
        self.last_raw = Some(raw);
        let value = self.wrap_base.saturating_add(raw as i64);
        if let Some(last) = self.last_value
            && value < last.saturating_sub(DISCONTINUITY_THRESHOLD)
        {
            // Segment timestamps restarted from zero (or jumped backwards).
            // Continue from the previous timestamp with a short gap so the
            // merged stream keeps a monotonic timeline.
            self.discontinuity_offset = self
                .discontinuity_offset
                .saturating_add(last.saturating_add(TIMESCALE_90K).saturating_sub(value));
        }
        let value = self
            .wrap_base
            .saturating_add(raw as i64)
            .saturating_add(self.discontinuity_offset);
        self.last_value = Some(value);
        value
    }
}

#[derive(Debug)]
struct PesUnit {
    data: Vec<u8>,
    key: i64,
}

fn signed_diff_33(a: u64, b: u64) -> i64 {
    let mask = (1_u64 << 33) - 1;
    let diff = a.wrapping_sub(b) & mask;
    if diff >= HALF_TS_MOD as u64 {
        diff as i64 - TS_MOD
    } else {
        diff as i64
    }
}

fn decode_timestamp(raw: &[u8]) -> Option<u64> {
    if raw.len() < 5 {
        return None;
    }
    Some(
        ((u64::from(raw[0] >> 1) & 0x07) << 30)
            | (u64::from(raw[1]) << 22)
            | ((u64::from(raw[2] >> 1) & 0x7F) << 15)
            | (u64::from(raw[3]) << 7)
            | (u64::from(raw[4] >> 1) & 0x7F),
    )
}

fn encode_timestamp(target: &mut [u8], value: i64) {
    if target.len() < 5 {
        return;
    }
    let value = (value as u64) & ((1_u64 << 33) - 1);
    let prefix = target[0] & 0xF0;
    target[0] = prefix | (((value >> 30) as u8 & 0x07) << 1) | 0x01;
    target[1] = (value >> 22) as u8;
    target[2] = (((value >> 15) as u8) & 0x7F) << 1 | 0x01;
    target[3] = (value >> 7) as u8;
    target[4] = ((value as u8) << 1) | 0x01;
}

fn parse_pat(payload: &[u8]) -> Option<u16> {
    let ptr = usize::from(*payload.first()?);
    let section = payload.get(1 + ptr..)?;
    if section.len() < 12 || section[0] != 0x00 {
        return None;
    }
    let section_length = (usize::from(section[1] & 0x0F) << 8) | usize::from(section[2]);
    if section_length < 9 {
        return None;
    }
    let end = 3 + section_length;
    if end > section.len() {
        return None;
    }
    let mut offset = 8;
    let mut program_pids = Vec::new();
    while offset + 4 <= end - 4 {
        let program = u16::from_be_bytes([section[offset], section[offset + 1]]);
        let pid = (u16::from(section[offset + 2] & 0x1F) << 8) | u16::from(section[offset + 3]);
        offset += 4;
        if program != 0 {
            program_pids.push(pid);
        }
    }
    program_pids.into_iter().find(|pid| *pid != 0x1FFF)
}

fn parse_pmt(payload: &[u8]) -> Option<Vec<StreamInfo>> {
    let ptr = usize::from(*payload.first()?);
    let section = payload.get(1 + ptr..)?;
    if section.len() < 16 || section[0] != 0x02 {
        return None;
    }
    let section_length = (usize::from(section[1] & 0x0F) << 8) | usize::from(section[2]);
    let end = 3 + section_length;
    if section_length < 13 || end > section.len() {
        return None;
    }
    let program_info_length = (usize::from(section[10] & 0x0F) << 8) | usize::from(section[11]);
    let mut offset = 12_usize.checked_add(program_info_length)?;
    let body_end = end.checked_sub(4)?;
    let mut streams = Vec::new();
    while offset + 5 <= body_end {
        let stream_type = section[offset];
        let pid = (u16::from(section[offset + 1] & 0x1F) << 8) | u16::from(section[offset + 2]);
        let es_info_length =
            (usize::from(section[offset + 3] & 0x0F) << 8) | usize::from(section[offset + 4]);
        offset += 5;
        if offset + es_info_length > body_end {
            break;
        }
        streams.push(StreamInfo {
            pid,
            stream_type,
            descriptors: section[offset..offset + es_info_length].to_vec(),
        });
        offset += es_info_length;
    }
    Some(streams)
}

fn packet_payload(packet: &[u8]) -> Option<&[u8]> {
    let afc = (packet[3] >> 4) & 0x03;
    if afc & 0x01 == 0 {
        return None;
    }
    let mut offset = 4;
    if afc & 0x02 != 0 {
        let af_len = usize::from(*packet.get(4)?);
        offset = 5 + af_len;
    }
    (offset < TS_PACKET).then(|| &packet[offset..])
}

fn scan_track(path: &Path, role: Role) -> Result<TrackInfo, MediaError> {
    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut packet = [0_u8; TS_PACKET];
    let mut pmt_pid: Option<u16> = None;
    let mut streams: Vec<StreamInfo> = Vec::new();
    let mut fallback_pid: Option<u16> = None;
    let mut packets_read = 0_usize;
    const SCAN_LIMIT: usize = 4096;

    loop {
        if packets_read >= SCAN_LIMIT
            && (streams
                .iter()
                .any(|stream| role.matches(stream.stream_type))
                || fallback_pid.is_some())
        {
            break;
        }
        match reader.read_exact(&mut packet) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(error) => return Err(MediaError::Io(error)),
        }
        if packet[0] != SYNC_BYTE {
            return Err(MediaError::UnsupportedManifest(
                "native MPEG-TS remuxing requires MPEG-TS segments".to_owned(),
            ));
        }
        packets_read += 1;
        let pid = (u16::from(packet[1] & 0x1F) << 8) | u16::from(packet[2]);
        let pusi = (packet[1] & 0x40) != 0;
        if pid == PID_PAT
            && pusi
            && let Some(payload) = packet_payload(&packet)
            && let Some(found) = parse_pat(payload)
        {
            pmt_pid = Some(found);
        } else if pmt_pid == Some(pid)
            && pusi
            && let Some(payload) = packet_payload(&packet)
            && let Some(found) = parse_pmt(payload)
            && !found.is_empty()
        {
            streams = found;
        }
        if pusi
            && fallback_pid.is_none()
            && pid != PID_PAT
            && Some(pid) != pmt_pid
            && let Some(payload) = packet_payload(&packet)
            && payload.len() >= 4
            && payload[0] == 0
            && payload[1] == 0
            && payload[2] == 1
        {
            let stream_id = payload[3];
            let matches = match role {
                Role::Video => (0xE0..=0xEF).contains(&stream_id),
                Role::Audio => (0xC0..=0xDF).contains(&stream_id),
            };
            if matches {
                fallback_pid = Some(pid);
            }
        }
        if streams
            .iter()
            .any(|stream| role.matches(stream.stream_type))
        {
            break;
        }
    }

    let picked = streams
        .iter()
        .find(|stream| role.matches(stream.stream_type));
    let (pid, stream_type, descriptors) = match picked {
        Some(stream) => (stream.pid, stream.stream_type, stream.descriptors.clone()),
        None => {
            let pid = fallback_pid
                .or_else(|| {
                    streams
                        .iter()
                        .find(|stream| stream.pid != PID_PAT && Some(stream.pid) != pmt_pid)
                        .map(|stream| stream.pid)
                })
                .ok_or_else(|| {
                    MediaError::UnsupportedManifest(
                        "native MPEG-TS remuxing could not find a usable track".to_owned(),
                    )
                })?;
            let info = streams.iter().find(|stream| stream.pid == pid);
            (
                pid,
                info.map_or_else(|| role.default_type(), |stream| stream.stream_type),
                info.map(|stream| stream.descriptors.clone())
                    .unwrap_or_default(),
            )
        }
    };
    Ok(TrackInfo {
        pid,
        stream_type,
        descriptors,
        role,
    })
}

struct PesReader {
    reader: BufReader<File>,
    pid: u16,
    pending: Option<Vec<u8>>,
    ready: VecDeque<PesUnit>,
    ignore_until_pusi: bool,
    clock: Clock,
    last_key: i64,
    eof: bool,
}

impl PesReader {
    fn open(path: &Path, info: &TrackInfo) -> Result<Self, MediaError> {
        Ok(Self {
            reader: BufReader::new(File::open(path)?),
            pid: info.pid,
            pending: None,
            ready: VecDeque::new(),
            ignore_until_pusi: false,
            clock: Clock::new(),
            last_key: 0,
            eof: false,
        })
    }

    fn finalize(&mut self) -> Result<(), MediaError> {
        let Some(mut data) = self.pending.take() else {
            return Ok(());
        };
        if data.len() < 9 || data[0] != 0 || data[1] != 0 || data[2] != 1 {
            return Ok(());
        }
        let flags = (data[7] >> 6) & 0x03;
        let header_len = usize::from(data[8]);
        if data.len() < 9 + header_len {
            return Ok(());
        }
        let pts_raw = if flags >= 2 && data.len() >= 14 {
            decode_timestamp(&data[9..14])
        } else {
            None
        };
        let dts_raw = if flags == 3 && data.len() >= 19 {
            decode_timestamp(&data[14..19])
        } else {
            None
        };
        let Some(base_raw) = dts_raw.or(pts_raw) else {
            let key = self.last_key;
            self.ready.push_back(PesUnit { data, key });
            return Ok(());
        };
        let base = self.clock.normalize(base_raw);
        self.last_key = base;
        if flags == 3
            && data.len() >= 19
            && let (Some(pts_raw), Some(_)) = (pts_raw, dts_raw)
        {
            let pts = base.saturating_add(signed_diff_33(pts_raw, base_raw));
            encode_timestamp(&mut data[9..14], pts);
            encode_timestamp(&mut data[14..19], base);
        } else if pts_raw.is_some() && data.len() >= 14 {
            encode_timestamp(&mut data[9..14], base);
        }
        self.ready.push_back(PesUnit { data, key: base });
        Ok(())
    }

    fn next_pes(&mut self) -> Result<Option<PesUnit>, MediaError> {
        loop {
            if let Some(unit) = self.ready.pop_front() {
                return Ok(Some(unit));
            }
            if self.eof {
                self.finalize()?;
                return Ok(self.ready.pop_front());
            }
            let mut packet = [0_u8; TS_PACKET];
            match self.reader.read_exact(&mut packet) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
                    self.eof = true;
                    continue;
                }
                Err(error) => return Err(MediaError::Io(error)),
            }
            if packet[0] != SYNC_BYTE {
                return Err(MediaError::UnsupportedManifest(
                    "native MPEG-TS remuxing requires MPEG-TS segments".to_owned(),
                ));
            }
            let pid = (u16::from(packet[1] & 0x1F) << 8) | u16::from(packet[2]);
            if pid != self.pid {
                continue;
            }
            let pusi = (packet[1] & 0x40) != 0;
            let Some(payload) = packet_payload(&packet) else {
                continue;
            };
            if pusi {
                if self.pending.is_some() {
                    self.finalize()?;
                }
                self.ignore_until_pusi = false;
                let mut next = payload.to_vec();
                if let Some(total) = bounded_len(&next)
                    && next.len() >= total
                {
                    next.truncate(total);
                    self.pending = Some(next);
                    self.finalize()?;
                    self.ignore_until_pusi = true;
                } else {
                    self.pending = Some(next);
                }
            } else if !self.ignore_until_pusi
                && let Some(pending) = self.pending.as_mut()
            {
                pending.extend_from_slice(payload);
                if let Some(total) = bounded_len(pending)
                    && pending.len() >= total
                {
                    pending.truncate(total);
                    self.finalize()?;
                    self.ignore_until_pusi = true;
                }
            }
        }
    }
}

fn bounded_len(data: &[u8]) -> Option<usize> {
    if data.len() < 6 {
        return None;
    }
    let len = usize::from(u16::from_be_bytes([data[4], data[5]]));
    (len != 0).then_some(6 + len)
}

struct TsWriter<W: Write> {
    writer: W,
    video_cc: u8,
    audio_cc: u8,
    pat_cc: u8,
    pmt_cc: u8,
    pcr_pid: u16,
    video_info: TrackInfo,
    audio_info: TrackInfo,
    last_psi_at: Option<i64>,
    last_pcr: Option<i64>,
}

impl<W: Write> TsWriter<W> {
    fn new(writer: W, video_info: TrackInfo, audio_info: TrackInfo) -> Self {
        let pcr_pid = video_info.role.output_pid();
        Self {
            writer,
            video_cc: 0,
            audio_cc: 0,
            pat_cc: 0,
            pmt_cc: 0,
            pcr_pid,
            video_info,
            audio_info,
            last_psi_at: None,
            last_pcr: None,
        }
    }

    fn write_packet(
        &mut self,
        pid: u16,
        pusi: bool,
        payload: &[u8],
        pcr: Option<i64>,
        cc: &mut u8,
    ) -> Result<(), MediaError> {
        let mut packet = [0xFF_u8; TS_PACKET];
        packet[0] = SYNC_BYTE;
        packet[1] = (if pusi { 0x40 } else { 0 }) | ((pid >> 8) as u8 & 0x1F);
        packet[2] = pid as u8;

        let max_payload = if pcr.is_some() { 176 } else { 184 };
        let take = payload.len().min(max_payload);
        if pcr.is_none() && take == 184 {
            packet[3] = 0x10 | (*cc & 0x0F);
            packet[4..188].copy_from_slice(&payload[..take]);
        } else {
            let af_len = 183 - take;
            packet[3] = 0x30 | (*cc & 0x0F);
            packet[4] = af_len as u8;
            if af_len >= 1 {
                if let Some(pcr) = pcr {
                    packet[5] = 0x10;
                    packet[6..12].copy_from_slice(&encode_pcr(pcr));
                } else {
                    packet[5] = 0x00;
                }
            }
            let payload_start = 5 + af_len;
            packet[payload_start..payload_start + take].copy_from_slice(&payload[..take]);
        }
        *cc = (*cc + 1) & 0x0F;
        self.writer.write_all(&packet)?;
        if take < payload.len() {
            self.write_continuation_packets(pid, &payload[take..], cc)?;
        }
        Ok(())
    }

    fn write_continuation_packets(
        &mut self,
        pid: u16,
        mut remainder: &[u8],
        cc: &mut u8,
    ) -> Result<(), MediaError> {
        while !remainder.is_empty() {
            let take = remainder.len().min(184);
            let mut packet = [0xFF_u8; TS_PACKET];
            packet[0] = SYNC_BYTE;
            packet[1] = ((pid >> 8) as u8) & 0x1F;
            packet[2] = pid as u8;
            if take == 184 {
                packet[3] = 0x10 | (*cc & 0x0F);
                packet[4..188].copy_from_slice(&remainder[..take]);
            } else {
                let af_len = 183 - take;
                packet[3] = 0x30 | (*cc & 0x0F);
                packet[4] = af_len as u8;
                if af_len >= 1 {
                    packet[5] = 0x00;
                }
                let payload_start = 5 + af_len;
                packet[payload_start..payload_start + take].copy_from_slice(&remainder[..take]);
            }
            *cc = (*cc + 1) & 0x0F;
            self.writer.write_all(&packet)?;
            remainder = &remainder[take..];
        }
        Ok(())
    }

    fn write_psi(&mut self) -> Result<(), MediaError> {
        let mut pat = Vec::with_capacity(17);
        pat.push(0x00);
        pat.extend_from_slice(&build_pat());
        let mut pat_cc = self.pat_cc;
        self.write_packet(PID_PAT, true, &pat, None, &mut pat_cc)?;
        self.pat_cc = pat_cc;

        let pmt_section = build_pmt(self.pcr_pid, &self.video_info, &self.audio_info);
        let mut pmt = Vec::with_capacity(1 + pmt_section.len());
        pmt.push(0x00);
        pmt.extend_from_slice(&pmt_section);
        if pmt.len() > 184 {
            return Err(MediaError::UnsupportedManifest(
                "PMT descriptors exceed one MPEG-TS packet".to_owned(),
            ));
        }
        let mut pmt_cc = self.pmt_cc;
        self.write_packet(OUTPUT_PMT_PID, true, &pmt, None, &mut pmt_cc)?;
        self.pmt_cc = pmt_cc;
        Ok(())
    }

    fn maybe_write_psi(&mut self, key: i64) -> Result<(), MediaError> {
        let should = self
            .last_psi_at
            .is_none_or(|last| key.saturating_sub(last) >= TIMESCALE_90K / 2);
        if should {
            self.write_psi()?;
            self.last_psi_at = Some(key);
        }
        Ok(())
    }

    fn write_pes(&mut self, unit: PesUnit, role: Role) -> Result<(), MediaError> {
        let pid = role.output_pid();
        let mut cc = match role {
            Role::Video => self.video_cc,
            Role::Audio => self.audio_cc,
        };
        let pcr = if role == Role::Audio {
            None
        } else {
            let mut value = unit.key.saturating_sub(TIMESCALE_90K / 10).max(0);
            if let Some(last) = self.last_pcr {
                value = value.max(last);
            }
            self.last_pcr = Some(value);
            Some(value)
        };
        self.write_packet(pid, true, &unit.data, pcr, &mut cc)?;
        match role {
            Role::Video => self.video_cc = cc,
            Role::Audio => self.audio_cc = cc,
        }
        Ok(())
    }

    fn finish(mut self) -> Result<(), MediaError> {
        self.writer.flush()?;
        Ok(())
    }
}

fn encode_pcr(timestamp_90k: i64) -> [u8; 6] {
    let base = (timestamp_90k.rem_euclid(TS_MOD) as u64) & ((1_u64 << 33) - 1);
    let ext = 0_u64;
    let b0 = (base >> 25) as u8;
    let b1 = (base >> 17) as u8;
    let b2 = (base >> 9) as u8;
    let b3 = (base >> 1) as u8;
    let b4 = (((base & 1) as u8) << 7) | 0x7E | ((ext >> 8) as u8 & 0x01);
    let b5 = ext as u8;
    [b0, b1, b2, b3, b4, b5]
}

fn build_pat() -> Vec<u8> {
    let mut section = Vec::with_capacity(16);
    section.push(0x00);
    section.push(0xB0);
    section.push(13);
    section.extend_from_slice(&0x0001_u16.to_be_bytes());
    section.push(0xC1);
    section.push(0x00);
    section.push(0x00);
    section.extend_from_slice(&0x0001_u16.to_be_bytes());
    section.push(0xE0 | ((OUTPUT_PMT_PID >> 8) as u8 & 0x1F));
    section.push(OUTPUT_PMT_PID as u8);
    let crc = crc32_mpeg(&section);
    section.extend_from_slice(&crc.to_be_bytes());
    section
}

fn build_pmt(pcr_pid: u16, video: &TrackInfo, audio: &TrackInfo) -> Vec<u8> {
    let mut streams = Vec::new();
    for (info, pid) in [(video, OUTPUT_VIDEO_PID), (audio, OUTPUT_AUDIO_PID)] {
        let mut desc = info.descriptors.clone();
        if desc.len() > 64 {
            desc.truncate(64);
        }
        streams.push(info.stream_type);
        streams.push(0xE0 | ((pid >> 8) as u8 & 0x1F));
        streams.push(pid as u8);
        streams.push(0xF0 | ((desc.len() >> 8) as u8 & 0x0F));
        streams.push(desc.len() as u8);
        streams.extend_from_slice(&desc);
    }
    let section_length = 9 + streams.len() + 4;
    let mut section = Vec::with_capacity(3 + section_length);
    section.push(0x02);
    section.push(0xB0 | ((section_length >> 8) as u8 & 0x0F));
    section.push(section_length as u8);
    section.extend_from_slice(&0x0001_u16.to_be_bytes());
    section.push(0xC1);
    section.push(0x00);
    section.push(0x00);
    section.push(0xE0 | ((pcr_pid >> 8) as u8 & 0x1F));
    section.push(pcr_pid as u8);
    section.push(0xF0);
    section.push(0x00);
    section.extend_from_slice(&streams);
    let crc = crc32_mpeg(&section);
    section.extend_from_slice(&crc.to_be_bytes());
    section
}

fn crc32_mpeg(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    for &byte in data {
        crc ^= u32::from(byte) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04C1_1DB7
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// Remuxes separate MPEG-TS video and audio tracks into `output` (a single
/// MPEG-TS file) without invoking `ffmpeg`.
pub(crate) fn remux_ts_files(
    video_path: &Path,
    audio_path: &Path,
    output: &Path,
) -> Result<(), MediaError> {
    let video_info = scan_track(video_path, Role::Video)?;
    let audio_info = scan_track(audio_path, Role::Audio)?;
    let mut video = PesReader::open(video_path, &video_info)?;
    let mut audio = PesReader::open(audio_path, &audio_info)?;
    let mut current_video = video.next_pes()?;
    let mut current_audio = audio.next_pes()?;
    if current_video.is_none() || current_audio.is_none() {
        return Err(MediaError::UnsupportedManifest(
            "native MPEG-TS remuxing found no elementary streams".to_owned(),
        ));
    }

    let parent = output.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let temp = tempfile::Builder::new()
        .prefix(".ts-remux-")
        .suffix(".ts")
        .tempfile_in(parent)?;
    let temp_path = temp.into_temp_path();
    let file = File::options().write(true).open(&temp_path)?;
    let mut writer = TsWriter::new(io::BufWriter::new(file), video_info, audio_info);

    while current_video.is_some() || current_audio.is_some() {
        let take_video = match (&current_video, &current_audio) {
            (Some(v), Some(a)) => v.key <= a.key,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => break,
        };
        let Some(unit) = (if take_video {
            current_video.take()
        } else {
            current_audio.take()
        }) else {
            break;
        };
        let role = if take_video { Role::Video } else { Role::Audio };
        writer.maybe_write_psi(unit.key)?;
        writer.write_pes(unit, role)?;
        if take_video {
            current_video = video.next_pes()?;
        } else {
            current_audio = audio.next_pes()?;
        }
    }
    writer.finish()?;
    File::options().write(true).open(&temp_path)?.sync_all()?;
    temp_path.persist(output).map_err(|error| error.error)?;
    sync_directory(parent)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn required<T>(value: Option<T>, what: &str) -> Result<T, std::io::Error> {
        value.ok_or_else(|| std::io::Error::other(format!("missing {what}")))
    }

    fn build_pes(stream_id: u8, pts: Option<u64>, dts: Option<u64>, payload: &[u8]) -> Vec<u8> {
        let mut data = vec![0x00, 0x00, 0x01, stream_id];
        let header_data_len = match (pts, dts) {
            (Some(_), Some(_)) => 10,
            (Some(_), None) => 5,
            _ => 0,
        };
        let total = 9 + header_data_len + payload.len();
        let pes_len = total - 6;
        data.extend_from_slice(&(pes_len as u16).to_be_bytes());
        data.push(0x80);
        let flags = match (pts, dts) {
            (Some(_), Some(_)) => 0xC0,
            (Some(_), None) => 0x80,
            _ => 0x00,
        };
        data.push(flags);
        data.push(header_data_len as u8);
        if let Some(pts) = pts {
            let prefix = if dts.is_some() { 0x30 } else { 0x20 };
            let mut buf = [0x21, 0, 1, 0, 1];
            buf[0] = prefix | 0x01;
            encode_timestamp(&mut buf, pts as i64);
            data.extend_from_slice(&buf);
        }
        if let Some(dts) = dts {
            let mut buf = [0x11, 0, 1, 0, 1];
            encode_timestamp(&mut buf, dts as i64);
            data.extend_from_slice(&buf);
        }
        data.extend_from_slice(payload);
        data
    }

    fn ts_packet(pid: u16, pusi: bool, payload: &[u8], cc: u8) -> Vec<u8> {
        let mut packet = vec![0xFF_u8; TS_PACKET];
        packet[0] = SYNC_BYTE;
        packet[1] = (if pusi { 0x40 } else { 0 }) | ((pid >> 8) as u8 & 0x1F);
        packet[2] = pid as u8;
        let take = payload.len().min(184);
        if take == 184 {
            packet[3] = 0x10 | (cc & 0x0F);
            packet[4..188].copy_from_slice(&payload[..take]);
        } else {
            let af_len = 183 - take;
            packet[3] = 0x30 | (cc & 0x0F);
            packet[4] = af_len as u8;
            if af_len >= 1 {
                packet[5] = 0;
            }
            let start = 5 + af_len;
            packet[start..start + take].copy_from_slice(&payload[..take]);
        }
        packet
    }

    fn track_file(
        path: &Path,
        stream_id: u8,
        pes_payloads: &[(u64, u64, Vec<u8>)],
    ) -> io::Result<()> {
        let mut bytes = Vec::new();
        let mut cc = 0_u8;
        for (pts, dts, payload) in pes_payloads {
            let pes = build_pes(stream_id, Some(*pts), Some(*dts), payload);
            let mut first = true;
            for chunk in pes.chunks(184) {
                bytes.extend(ts_packet(0x0100, first, chunk, cc));
                first = false;
                cc = (cc + 1) & 0x0F;
            }
        }
        fs::write(path, bytes)
    }

    #[test]
    fn interleaves_video_and_audio_by_dts_and_rewrites_pids()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let video_path = temp.path().join("video.ts");
        let audio_path = temp.path().join("audio.ts");
        let output = temp.path().join("merged.ts");
        track_file(
            &video_path,
            0xE0,
            &[
                (0, 0, b"VIDEO-FRAME-0".to_vec()),
                (3600, 3600, b"VIDEO-FRAME-1".to_vec()),
                (7200, 7200, b"VIDEO-FRAME-2".to_vec()),
            ],
        )?;
        track_file(
            &audio_path,
            0xC0,
            &[
                (1800, 1800, b"AUDIO-FRAME-0".to_vec()),
                (5400, 5400, b"AUDIO-FRAME-1".to_vec()),
            ],
        )?;
        remux_ts_files(&video_path, &audio_path, &output)?;
        let bytes = fs::read(&output)?;
        assert_eq!(bytes.len() % TS_PACKET, 0);
        assert!(bytes.chunks(TS_PACKET).all(|packet| packet[0] == SYNC_BYTE));

        let mut order = Vec::new();
        let mut pmt_streams = Vec::new();
        for packet in bytes.chunks(TS_PACKET) {
            let pid = (u16::from(packet[1] & 0x1F) << 8) | u16::from(packet[2]);
            let pusi = (packet[1] & 0x40) != 0;
            if pid == PID_PAT && pusi {
                let payload = required(packet_payload(packet), "PAT payload")?;
                assert_eq!(parse_pat(payload), Some(OUTPUT_PMT_PID));
            }
            if pid == OUTPUT_PMT_PID && pusi {
                let payload = required(packet_payload(packet), "PMT payload")?;
                let streams = required(parse_pmt(payload), "PMT")?;
                pmt_streams = streams
                    .into_iter()
                    .map(|stream| (stream.pid, stream.stream_type))
                    .collect();
            }
            if pusi && (pid == OUTPUT_VIDEO_PID || pid == OUTPUT_AUDIO_PID) {
                let payload = required(packet_payload(packet), "PES payload")?;
                assert_eq!(&payload[..3], &[0, 0, 1]);
                let flags = (payload[7] >> 6) & 0x03;
                assert_eq!(flags, 3);
                let dts = required(decode_timestamp(&payload[14..19]), "DTS")?;
                order.push((pid, dts));
            }
        }
        assert_eq!(
            pmt_streams,
            vec![
                (OUTPUT_VIDEO_PID, DEFAULT_VIDEO_TYPE),
                (OUTPUT_AUDIO_PID, DEFAULT_AUDIO_TYPE)
            ]
        );
        let dts: Vec<u64> = order.iter().map(|(_, dts)| *dts).collect();
        assert_eq!(dts, vec![0, 1800, 3600, 5400, 7200]);
        let pids: Vec<u16> = order.iter().map(|(pid, _)| *pid).collect();
        assert_eq!(
            pids,
            vec![
                OUTPUT_VIDEO_PID,
                OUTPUT_AUDIO_PID,
                OUTPUT_VIDEO_PID,
                OUTPUT_AUDIO_PID,
                OUTPUT_VIDEO_PID
            ]
        );
        Ok(())
    }

    #[test]
    fn restarts_timeline_when_segment_timestamps_reset() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let video_path = temp.path().join("video.ts");
        let audio_path = temp.path().join("audio.ts");
        let output = temp.path().join("merged.ts");
        // Two segments whose timestamps both restart from zero.
        track_file(
            &video_path,
            0xE0,
            &[
                (0, 0, b"V0".to_vec()),
                (720_000, 720_000, b"V1".to_vec()),
                (0, 0, b"V2".to_vec()),
            ],
        )?;
        track_file(
            &audio_path,
            0xC0,
            &[(0, 0, b"A0".to_vec()), (0, 0, b"A1".to_vec())],
        )?;
        remux_ts_files(&video_path, &audio_path, &output)?;
        let bytes = fs::read(&output)?;
        let mut keys = Vec::new();
        for packet in bytes.chunks(TS_PACKET) {
            let pid = (u16::from(packet[1] & 0x1F) << 8) | u16::from(packet[2]);
            let pusi = (packet[1] & 0x40) != 0;
            if pusi && pid == OUTPUT_VIDEO_PID {
                let payload = required(packet_payload(packet), "payload")?;
                keys.push(required(decode_timestamp(&payload[14..19]), "DTS")? as i64);
            }
        }
        assert_eq!(keys.len(), 3);
        assert!(keys[0] < keys[1]);
        assert!(
            keys[1] < keys[2],
            "timestamps must recover from reset: {keys:?}"
        );
        Ok(())
    }

    #[test]
    fn remuxes_large_unbounded_video_and_bounded_audio_pes()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let video_path = temp.path().join("video.ts");
        let audio_path = temp.path().join("audio.ts");
        let output = temp.path().join("merged.ts");

        let mut video_pes = Vec::new();
        let mut audio_pes = Vec::new();
        let mut video_bytes = Vec::new();
        let mut audio_bytes = Vec::new();
        let mut cc = 0_u8;
        for (pts, dts, tag) in [(0_u64, 0_u64, b'V'), (3600, 3600, b'W'), (7200, 7200, b'X')] {
            let payload = vec![tag; 1000];
            let mut pes = build_pes(0xE0, Some(pts), Some(dts), &payload);
            pes[4] = 0;
            pes[5] = 0;
            video_pes.push(pes.clone());
            let mut first = true;
            for chunk in pes.chunks(184) {
                video_bytes.extend(ts_packet(OUTPUT_VIDEO_PID, first, chunk, cc));
                first = false;
                cc = (cc + 1) & 0x0F;
            }
        }
        for (pts, tag) in [(0_u64, b'A'), (1920, b'B')] {
            let payload = vec![tag; 700];
            let pes = build_pes(0xC0, Some(pts), None, &payload);
            audio_pes.push(pes.clone());
            let mut first = true;
            for chunk in pes.chunks(184) {
                audio_bytes.extend(ts_packet(OUTPUT_AUDIO_PID, first, chunk, cc));
                first = false;
                cc = (cc + 1) & 0x0F;
            }
        }
        fs::write(&video_path, video_bytes)?;
        fs::write(&audio_path, audio_bytes)?;

        remux_ts_files(&video_path, &audio_path, &output)?;
        let bytes = fs::read(&output)?;
        assert_eq!(bytes.len() % TS_PACKET, 0);

        let mut collected: std::collections::BTreeMap<u16, Vec<Vec<u8>>> = Default::default();
        let mut pending: std::collections::BTreeMap<u16, Vec<u8>> = Default::default();
        let mut pcr_values = Vec::new();
        for packet in bytes.chunks(TS_PACKET) {
            assert_eq!(packet[0], SYNC_BYTE);
            let pid = (u16::from(packet[1] & 0x1F) << 8) | u16::from(packet[2]);
            if (packet[3] >> 4) & 0x02 != 0 && packet[4] >= 7 && packet[5] & 0x10 != 0 {
                let pcr = (u64::from(packet[6]) << 25)
                    | (u64::from(packet[7]) << 17)
                    | (u64::from(packet[8]) << 9)
                    | (u64::from(packet[9]) << 1)
                    | (u64::from(packet[10]) >> 7);
                pcr_values.push(pcr);
            }
            if pid != OUTPUT_VIDEO_PID && pid != OUTPUT_AUDIO_PID {
                continue;
            }
            let pusi = (packet[1] & 0x40) != 0;
            let payload = required(packet_payload(packet), "payload")?;
            if pusi && let Some(previous) = pending.insert(pid, payload.to_vec()) {
                collected.entry(pid).or_default().push(previous);
            } else if pusi {
                pending.insert(pid, payload.to_vec());
            } else if let Some(data) = pending.get_mut(&pid) {
                data.extend_from_slice(payload);
            }
        }
        for (pid, data) in pending {
            collected.entry(pid).or_default().push(data);
        }
        assert_eq!(collected.get(&OUTPUT_VIDEO_PID), Some(&video_pes));
        assert_eq!(collected.get(&OUTPUT_AUDIO_PID), Some(&audio_pes));
        assert!(!pcr_values.is_empty());
        assert_eq!(pcr_values[0], 0, "PCR must not start wrapped near 2^33");
        assert!(pcr_values.windows(2).all(|pair| pair[0] <= pair[1]));
        Ok(())
    }
}
