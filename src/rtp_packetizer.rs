use bytes::Bytes;
use webrtc::rtp::extension::playout_delay_extension::PlayoutDelayExtension;
use webrtc::rtp::header::Header;
use webrtc::rtp::packet::Packet;

use crate::encoder::VideoCodec;

const MAX_RTP_PAYLOAD: usize = 1180;

pub fn adaptive_playout_delay(rtt_ms: f64, loss_rate: f64) -> PlayoutDelayExtension {
    if rtt_ms <= 5.0 && loss_rate < 0.01 {
        PlayoutDelayExtension {
            min_delay: 0,
            max_delay: 0,
        }
    } else if rtt_ms <= 20.0 && loss_rate < 0.02 {
        PlayoutDelayExtension {
            min_delay: 0,
            max_delay: 2,
        }
    } else if rtt_ms <= 60.0 && loss_rate < 0.03 {
        PlayoutDelayExtension {
            min_delay: 1,
            max_delay: 8,
        }
    } else {
        PlayoutDelayExtension {
            min_delay: 2,
            max_delay: 15,
        }
    }
}

pub fn split_annex_b_nalus(data: &[u8]) -> Vec<&[u8]> {
    let mut nalus = Vec::new();
    let mut i = 0usize;
    let mut nalu_start: Option<usize> = None;

    while i < data.len() {
        let sc_len = if i + 2 < data.len() && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            3
        } else if i + 3 < data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            4
        } else {
            0
        };

        if sc_len > 0 {
            if let Some(start) = nalu_start {
                if i > start {
                    nalus.push(&data[start..i]);
                }
            }
            i += sc_len;
            nalu_start = Some(i);
        } else {
            i += 1;
        }
    }
    if let Some(start) = nalu_start {
        if data.len() > start {
            nalus.push(&data[start..]);
        }
    }
    nalus
}

pub fn is_keyframe(codec: VideoCodec, annex_b: &[u8]) -> bool {
    split_annex_b_nalus(annex_b)
        .into_iter()
        .any(|nalu| match codec {
            VideoCodec::H264 => !nalu.is_empty() && (nalu[0] & 0x1F) == 5,
            VideoCodec::H265 => {
                if nalu.len() < 2 {
                    return false;
                }
                let nal_type = (nalu[0] >> 1) & 0x3F;
                (16..=21).contains(&nal_type)
            }
        })
}

pub fn packetize_annex_b(
    codec: VideoCodec,
    annex_b: &[u8],
    rtp_ts_90k: u32,
    seq: &mut u16,
) -> Vec<Packet> {
    let nalus = split_annex_b_nalus(annex_b);
    if nalus.is_empty() {
        return Vec::new();
    }

    let mut payloads: Vec<Vec<u8>> = Vec::with_capacity(nalus.len() + 4);
    match codec {
        VideoCodec::H264 => packetize_h264_nalus(&nalus, &mut payloads),
        VideoCodec::H265 => packetize_h265_nalus(&nalus, &mut payloads),
    }

    let count = payloads.len();
    let mut packets = Vec::with_capacity(count);
    for (idx, pl) in payloads.into_iter().enumerate() {
        let s = *seq;
        *seq = seq.wrapping_add(1);
        packets.push(Packet {
            header: Header {
                version: 2,
                marker: idx + 1 == count,
                sequence_number: s,
                timestamp: rtp_ts_90k,
                ..Default::default()
            },
            payload: Bytes::from(pl),
        });
    }
    packets
}

fn packetize_h264_nalus(nalus: &[&[u8]], out: &mut Vec<Vec<u8>>) {
    let mut idx = 0usize;
    while idx < nalus.len() {
        let nalu = nalus[idx];
        if nalu.is_empty() {
            idx += 1;
            continue;
        }
        let nal_type = nalu[0] & 0x1F;
        // Bundle consecutive small parameter sets (SPS/PPS/SEI) into STAP-A (type 24)
        if matches!(nal_type, 6..=8) && nalu.len() + 3 <= MAX_RTP_PAYLOAD {
            let mut stap = Vec::with_capacity(MAX_RTP_PAYLOAD.min(256));
            let f_nri = nalu[0] & 0xE0;
            stap.push(f_nri | 24);
            let mut j = idx;
            let mut bundled = 0usize;
            while j < nalus.len() {
                let candidate = nalus[j];
                if candidate.is_empty() {
                    j += 1;
                    continue;
                }
                let ct = candidate[0] & 0x1F;
                if !matches!(ct, 6..=8) || stap.len() + 2 + candidate.len() > MAX_RTP_PAYLOAD {
                    break;
                }
                let len = candidate.len() as u16;
                stap.extend_from_slice(&len.to_be_bytes());
                stap.extend_from_slice(candidate);
                bundled += 1;
                j += 1;
            }
            if bundled >= 2 {
                out.push(stap);
                idx = j;
                continue;
            }
        }

        if nalu.len() <= MAX_RTP_PAYLOAD {
            out.push(nalu.to_vec());
        } else {
            // FU-A fragmentation (RFC 6184 Section 5.8)
            let f_nri = nalu[0] & 0xE0;
            let fu_indicator = f_nri | 28;
            let body = &nalu[1..];
            let max_frag = MAX_RTP_PAYLOAD - 2;
            let mut off = 0usize;
            while off < body.len() {
                let end = (off + max_frag).min(body.len());
                let is_start = off == 0;
                let is_end = end == body.len();
                let mut fu_hdr = nal_type;
                if is_start {
                    fu_hdr |= 0x80;
                }
                if is_end {
                    fu_hdr |= 0x40;
                }
                let mut pkt = Vec::with_capacity(2 + (end - off));
                pkt.push(fu_indicator);
                pkt.push(fu_hdr);
                pkt.extend_from_slice(&body[off..end]);
                out.push(pkt);
                off = end;
            }
        }
        idx += 1;
    }
}

fn packetize_h265_nalus(nalus: &[&[u8]], out: &mut Vec<Vec<u8>>) {
    let mut idx = 0usize;
    while idx < nalus.len() {
        let nalu = nalus[idx];
        if nalu.len() < 2 {
            idx += 1;
            continue;
        }
        let nal_type = (nalu[0] >> 1) & 0x3F;
        // Bundle consecutive VPS/SPS/PPS/SEI (32, 33, 34, 39) into AP (type 48)
        if matches!(nal_type, 32 | 33 | 34 | 39) && nalu.len() + 4 <= MAX_RTP_PAYLOAD {
            let mut ap = Vec::with_capacity(MAX_RTP_PAYLOAD.min(256));
            let b0 = (nalu[0] & 0x81) | (48 << 1);
            let b1 = nalu[1];
            ap.push(b0);
            ap.push(b1);
            let mut j = idx;
            let mut bundled = 0usize;
            while j < nalus.len() {
                let candidate = nalus[j];
                if candidate.len() < 2 {
                    j += 1;
                    continue;
                }
                let ct = (candidate[0] >> 1) & 0x3F;
                if !matches!(ct, 32 | 33 | 34 | 39)
                    || ap.len() + 2 + candidate.len() > MAX_RTP_PAYLOAD
                {
                    break;
                }
                let len = candidate.len() as u16;
                ap.extend_from_slice(&len.to_be_bytes());
                ap.extend_from_slice(candidate);
                bundled += 1;
                j += 1;
            }
            if bundled >= 2 {
                out.push(ap);
                idx = j;
                continue;
            }
        }

        if nalu.len() <= MAX_RTP_PAYLOAD {
            out.push(nalu.to_vec());
        } else {
            // FU fragmentation (RFC 7798 Section 4.4.3)
            let b0 = (nalu[0] & 0x81) | (49 << 1);
            let b1 = nalu[1];
            let body = &nalu[2..];
            let max_frag = MAX_RTP_PAYLOAD - 3;
            let mut off = 0usize;
            while off < body.len() {
                let end = (off + max_frag).min(body.len());
                let is_start = off == 0;
                let is_end = end == body.len();
                let mut fu_hdr = nal_type;
                if is_start {
                    fu_hdr |= 0x80;
                }
                if is_end {
                    fu_hdr |= 0x40;
                }
                let mut pkt = Vec::with_capacity(3 + (end - off));
                pkt.push(b0);
                pkt.push(b1);
                pkt.push(fu_hdr);
                pkt.extend_from_slice(&body[off..end]);
                out.push(pkt);
                off = end;
            }
        }
        idx += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_annex_b_handles_3_and_4_byte_start_codes() {
        let stream = [
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1f, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80, 0, 0, 0, 1, 0x65,
            0x88, 0x84,
        ];
        let nalus = split_annex_b_nalus(&stream);
        assert_eq!(nalus.len(), 3);
        assert_eq!(nalus[0], &[0x67, 0x42, 0x00, 0x1f]);
        assert_eq!(nalus[1], &[0x68, 0xce, 0x3c, 0x80]);
        assert_eq!(nalus[2], &[0x65, 0x88, 0x84]);
        assert!(split_annex_b_nalus(&[]).is_empty());
    }

    #[test]
    fn is_keyframe_detects_h264_and_h265_irap() {
        let h264_idr = [0, 0, 0, 1, 0x67, 0x42, 0, 0, 1, 0x65, 0x88];
        let h264_p = [0, 0, 0, 1, 0x41, 0x9a, 0x22];
        assert!(is_keyframe(VideoCodec::H264, &h264_idr));
        assert!(!is_keyframe(VideoCodec::H264, &h264_p));

        let h265_idr = [0, 0, 0, 1, (19 << 1), 0x01, 0xaa];
        let h265_cra = [0, 0, 1, (21 << 1), 0x01, 0xbb];
        let h265_trail = [0, 0, 0, 1, (1 << 1), 0x01, 0xcc];
        assert!(is_keyframe(VideoCodec::H265, &h265_idr));
        assert!(is_keyframe(VideoCodec::H265, &h265_cra));
        assert!(!is_keyframe(VideoCodec::H265, &h265_trail));
    }

    #[test]
    fn packetize_h264_stap_a_and_fua_fragmentation() {
        let mut frame = vec![
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1f, // SPS
            0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80, // PPS
            0, 0, 0, 1, 0x65, // IDR header
        ];
        frame.extend(vec![0xAB; 2500]);

        let mut seq = 65535u16;
        let pkts = packetize_annex_b(VideoCodec::H264, &frame, 90_000, &mut seq);
        assert!(pkts.len() >= 4);
        assert_eq!(pkts[0].payload[0] & 0x1F, 24); // STAP-A
        assert_eq!(pkts[0].header.sequence_number, 65535);
        assert_eq!(pkts[1].header.sequence_number, 0);
        assert_eq!(seq, (pkts.len() as u16).wrapping_sub(1));

        // Check FU-A headers and MTU bound
        for (i, pkt) in pkts[1..].iter().enumerate() {
            assert!(pkt.payload.len() <= MAX_RTP_PAYLOAD);
            assert_eq!(pkt.payload[0] & 0x1F, 28);
            assert_eq!(pkt.payload[1] & 0x1F, 5);
            let is_start = (pkt.payload[1] & 0x80) != 0;
            let is_end = (pkt.payload[1] & 0x40) != 0;
            assert_eq!(is_start, i == 0);
            assert_eq!(is_end, i + 2 == pkts.len());
            assert_eq!(pkt.header.marker, i + 2 == pkts.len());
        }
        assert!(!pkts[0].header.marker);
    }

    #[test]
    fn packetize_h265_ap_and_fu_fragmentation() {
        let mut frame = vec![
            0,
            0,
            0,
            1,
            (32 << 1),
            0x01,
            0x11,
            0x22, // VPS
            0,
            0,
            0,
            1,
            (33 << 1),
            0x01,
            0x33,
            0x44, // SPS
            0,
            0,
            0,
            1,
            (34 << 1),
            0x01,
            0x55,
            0x66, // PPS
            0,
            0,
            0,
            1,
            (19 << 1),
            0x01, // IDR_W_RADL
        ];
        frame.extend(vec![0xCD; 2500]);

        let mut seq = 10u16;
        let pkts = packetize_annex_b(VideoCodec::H265, &frame, 180_000, &mut seq);
        assert!(pkts.len() >= 4);
        assert_eq!((pkts[0].payload[0] >> 1) & 0x3F, 48); // AP
        for (i, pkt) in pkts[1..].iter().enumerate() {
            assert!(pkt.payload.len() <= MAX_RTP_PAYLOAD);
            assert_eq!((pkt.payload[0] >> 1) & 0x3F, 49); // FU
            assert_eq!(pkt.payload[2] & 0x3F, 19);
            assert_eq!((pkt.payload[2] & 0x80) != 0, i == 0);
            assert_eq!((pkt.payload[2] & 0x40) != 0, i + 2 == pkts.len());
            assert_eq!(pkt.header.marker, i + 2 == pkts.len());
        }
    }

    #[test]
    fn adaptive_playout_delay_buckets() {
        let d0 = adaptive_playout_delay(2.0, 0.0);
        assert_eq!((d0.min_delay, d0.max_delay), (0, 0));

        let d1 = adaptive_playout_delay(15.0, 0.01);
        assert_eq!((d1.min_delay, d1.max_delay), (0, 2));

        let d2 = adaptive_playout_delay(45.0, 0.02);
        assert_eq!((d2.min_delay, d2.max_delay), (1, 8));

        let d3 = adaptive_playout_delay(80.0, 0.05);
        assert_eq!((d3.min_delay, d3.max_delay), (2, 15));
    }
}
