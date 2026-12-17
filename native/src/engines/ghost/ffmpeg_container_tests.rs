use super::*;

const SAMPLE: &[u8] = include_bytes!("../../../tests/fixtures/youtube_video_header.bin");

fn approx(left: f64, right: f64) {
    assert!((left - right).abs() < 1e-6, "expected {right}, got {left}");
}

fn build_track_box(
    handler_type: &[u8; 4],
    timescale: u32,
    sample_count: u32,
    sample_delta: u32,
    sample_size: u32,
    chunk_offsets: &[u32],
    sync_samples: Option<&[u32]>,
) -> Vec<u8> {
    let duration = sample_count * sample_delta;
    let mut tkhd_payload = vec![0u8; 84];
    tkhd_payload[0..4].copy_from_slice(&[0, 0, 0, 3]);
    tkhd_payload[12..16]
        .copy_from_slice(&(if handler_type == b"vide" { 1u32 } else { 2u32 }).to_be_bytes());
    tkhd_payload[20..24].copy_from_slice(&duration.to_be_bytes());
    let tkhd = build_box(b"tkhd", &tkhd_payload);

    let mut mdhd_payload = vec![0u8; 24];
    mdhd_payload[12..16].copy_from_slice(&timescale.to_be_bytes());
    mdhd_payload[16..20].copy_from_slice(&duration.to_be_bytes());
    let mdhd = build_box(b"mdhd", &mdhd_payload);

    let mut hdlr_payload = vec![0u8; 8];
    hdlr_payload.extend_from_slice(handler_type);
    hdlr_payload.extend_from_slice(&[0u8; 12]);
    hdlr_payload.extend_from_slice(b"Handler\0");
    let hdlr = build_box(b"hdlr", &hdlr_payload);

    let mut stsd_payload = vec![0u8; 4];
    stsd_payload.extend_from_slice(&1u32.to_be_bytes());
    stsd_payload.extend_from_slice(&build_box(b"avc1", &[0u8; 78]));
    let stsd = build_box(b"stsd", &stsd_payload);

    let mut stts_payload = vec![0u8; 4];
    stts_payload.extend_from_slice(&1u32.to_be_bytes());
    stts_payload.extend_from_slice(&sample_count.to_be_bytes());
    stts_payload.extend_from_slice(&sample_delta.to_be_bytes());
    let stts = build_box(b"stts", &stts_payload);

    let mut stsc_payload = vec![0u8; 4];
    stsc_payload.extend_from_slice(&1u32.to_be_bytes());
    stsc_payload.extend_from_slice(&1u32.to_be_bytes());
    stsc_payload.extend_from_slice(&1u32.to_be_bytes());
    stsc_payload.extend_from_slice(&1u32.to_be_bytes());
    let stsc = build_box(b"stsc", &stsc_payload);

    let mut stsz_payload = vec![0u8; 4];
    stsz_payload.extend_from_slice(&sample_size.to_be_bytes());
    stsz_payload.extend_from_slice(&sample_count.to_be_bytes());
    let stsz = build_box(b"stsz", &stsz_payload);

    let mut stco_payload = vec![0u8; 4];
    stco_payload.extend_from_slice(&(chunk_offsets.len() as u32).to_be_bytes());
    for offset in chunk_offsets {
        stco_payload.extend_from_slice(&offset.to_be_bytes());
    }
    let stco = build_box(b"stco", &stco_payload);

    let mut stbl_children = vec![stsd, stts];
    if let Some(samples) = sync_samples {
        let mut stss_payload = vec![0u8; 4];
        stss_payload.extend_from_slice(&(samples.len() as u32).to_be_bytes());
        for sample in samples {
            stss_payload.extend_from_slice(&sample.to_be_bytes());
        }
        stbl_children.push(build_box(b"stss", &stss_payload));
    }
    stbl_children.extend([stsc, stsz, stco]);
    let mut stbl_payload = Vec::new();
    for child in stbl_children {
        stbl_payload.extend_from_slice(&child);
    }
    let stbl = build_box(b"stbl", &stbl_payload);
    let minf = build_box(b"minf", &stbl);
    let mut mdia_payload = Vec::new();
    mdia_payload.extend_from_slice(&mdhd);
    mdia_payload.extend_from_slice(&hdlr);
    mdia_payload.extend_from_slice(&minf);
    let mdia = build_box(b"mdia", &mdia_payload);
    let mut trak_payload = Vec::new();
    trak_payload.extend_from_slice(&tkhd);
    trak_payload.extend_from_slice(&mdia);
    build_box(b"trak", &trak_payload)
}

fn build_progressive_mp4(faststart: bool, padding_size: usize) -> Vec<u8> {
    let ftyp = build_box(b"ftyp", b"isom\x00\x00\x02\x00isomiso2mp41");
    let sample_count = 10u32;
    let video_sample_size = 1000usize;
    let audio_sample_size = 500usize;
    let stride = video_sample_size + audio_sample_size;

    let mut chunks = Vec::new();
    for i in 0..sample_count {
        let v_tag = format!("VID_{i:02}_");
        chunks.extend_from_slice(v_tag.as_bytes());
        chunks.extend(std::iter::repeat(i as u8).take(video_sample_size - v_tag.len()));
        let a_tag = format!("AUD_{i:02}_");
        chunks.extend_from_slice(a_tag.as_bytes());
        chunks.extend(std::iter::repeat(i as u8).take(audio_sample_size - a_tag.len()));
    }
    if padding_size > 0 {
        chunks.extend(std::iter::repeat(0u8).take(padding_size));
    }
    let mdat = build_box(b"mdat", &chunks);

    let mut mvhd_payload = vec![0u8; 100];
    mvhd_payload[12..16].copy_from_slice(&1000u32.to_be_bytes());
    mvhd_payload[16..20].copy_from_slice(&(sample_count * 1000).to_be_bytes());
    let mvhd = build_box(b"mvhd", &mvhd_payload);

    let make_moov = |mdat_data_start: usize| -> Vec<u8> {
        let v_offsets: Vec<u32> = (0..sample_count)
            .map(|i| (mdat_data_start + i as usize * stride) as u32)
            .collect();
        let a_offsets: Vec<u32> = (0..sample_count)
            .map(|i| (mdat_data_start + i as usize * stride + video_sample_size) as u32)
            .collect();
        let v_trak = build_track_box(
            b"vide",
            1000,
            sample_count,
            1000,
            video_sample_size as u32,
            &v_offsets,
            Some(&[1, 3, 5, 7, 9]),
        );
        let a_trak = build_track_box(
            b"soun",
            1000,
            sample_count,
            1000,
            audio_sample_size as u32,
            &a_offsets,
            None,
        );
        let mut moov_payload = Vec::new();
        moov_payload.extend_from_slice(&mvhd);
        moov_payload.extend_from_slice(&v_trak);
        moov_payload.extend_from_slice(&a_trak);
        build_box(b"moov", &moov_payload)
    };

    if faststart {
        let dummy_moov = make_moov(0);
        let mdat_data_start = ftyp.len() + dummy_moov.len() + 8;
        let moov = make_moov(mdat_data_start);
        let mut out = Vec::new();
        out.extend_from_slice(&ftyp);
        out.extend_from_slice(&moov);
        out.extend_from_slice(&mdat);
        out
    } else {
        let mdat_data_start = ftyp.len() + 8;
        let moov = make_moov(mdat_data_start);
        let mut out = Vec::new();
        out.extend_from_slice(&ftyp);
        out.extend_from_slice(&mdat);
        out.extend_from_slice(&moov);
        out
    }
}

fn build_fragmented_mp4_header(
    segment_count: u16,
    segment_size: u32,
    segment_duration: u32,
) -> Vec<u8> {
    let ftyp = build_box(b"ftyp", b"iso5\x00\x00\x02\x00iso5iso6mp41");
    let mvex = build_box(b"mvex", &build_box(b"trex", &[0u8; 24]));
    let mut moov_payload = Vec::new();
    moov_payload.extend_from_slice(&build_box(b"mvhd", &[0u8; 100]));
    moov_payload.extend_from_slice(&mvex);
    let moov = build_box(b"moov", &moov_payload);

    let mut sidx_body = Vec::new();
    sidx_body.extend_from_slice(&[0u8; 4]);
    sidx_body.extend_from_slice(&1u32.to_be_bytes());
    sidx_body.extend_from_slice(&1000u32.to_be_bytes());
    sidx_body.extend_from_slice(&0u32.to_be_bytes());
    sidx_body.extend_from_slice(&0u32.to_be_bytes());
    sidx_body.extend_from_slice(&0u16.to_be_bytes());
    sidx_body.extend_from_slice(&segment_count.to_be_bytes());
    for _ in 0..segment_count {
        sidx_body.extend_from_slice(&segment_size.to_be_bytes());
        sidx_body.extend_from_slice(&segment_duration.to_be_bytes());
        sidx_body.extend_from_slice(&0x9000_0000u32.to_be_bytes());
    }
    let sidx = build_box(b"sidx", &sidx_body);
    let mut out = Vec::new();
    out.extend_from_slice(&ftyp);
    out.extend_from_slice(&moov);
    out.extend_from_slice(&sidx);
    out.extend_from_slice(&[0, 0, 0, 0x18]);
    out.extend_from_slice(b"moof");
    out
}

fn build_ebml_id(ebml_id: u32) -> Vec<u8> {
    for length in 1..=4usize {
        if (ebml_id as u64) < (1u64 << (8 * length)) {
            let bytes = ebml_id.to_be_bytes();
            return bytes[4 - length..].to_vec();
        }
    }
    panic!("id too large");
}

fn build_vint_size(size: u64) -> Vec<u8> {
    for length in 1..=8usize {
        let max_val = (1u64 << (7 * length)) - 2;
        if size <= max_val {
            let val = size | (1u64 << (7 * length));
            let bytes = val.to_be_bytes();
            return bytes[8 - length..].to_vec();
        }
    }
    panic!("size too large");
}

fn build_uint_element(ebml_id: u32, value: u64) -> Vec<u8> {
    let bit_length = 64 - value.leading_zeros() as usize;
    let length = ((bit_length + 7) / 8).max(1);
    let payload = &value.to_be_bytes()[8 - length..];
    let mut out = build_ebml_id(ebml_id);
    out.extend_from_slice(&build_vint_size(payload.len() as u64));
    out.extend_from_slice(payload);
    out
}

fn build_webm_header_with_cues(
    cue_count: usize,
    cluster_stride: usize,
    cue_interval_ms: u64,
) -> Vec<u8> {
    let mut ebml = build_ebml_id(0x1A45_DFA3);
    ebml.extend_from_slice(&build_vint_size(4));
    ebml.extend_from_slice(&[0x42, 0x86, 0x81, 0x01]);

    let timecode_scale = build_uint_element(0x2AD7_B1, 1_000_000);
    let duration_value = (cue_count as u64 * cue_interval_ms) as f64;
    let mut duration_elem = build_ebml_id(0x4489);
    duration_elem.extend_from_slice(&build_vint_size(8));
    duration_elem.extend_from_slice(&duration_value.to_be_bytes());
    let mut info_payload = timecode_scale;
    info_payload.extend_from_slice(&duration_elem);
    let mut info = build_ebml_id(0x1549_A966);
    info.extend_from_slice(&build_vint_size(info_payload.len() as u64));
    info.extend_from_slice(&info_payload);

    let mut cue_points = Vec::new();
    for i in 0..cue_count {
        let cue_time = build_uint_element(0xB3, i as u64 * cue_interval_ms);
        let cue_cluster_pos = build_uint_element(0xF1, 100_000 + i as u64 * cluster_stride as u64);
        let mut cue_track_pos = build_ebml_id(0xB7);
        cue_track_pos.extend_from_slice(&build_vint_size(cue_cluster_pos.len() as u64));
        cue_track_pos.extend_from_slice(&cue_cluster_pos);
        let mut point_payload = cue_time;
        point_payload.extend_from_slice(&cue_track_pos);
        cue_points.extend_from_slice(&build_ebml_id(0xBB));
        cue_points.extend_from_slice(&build_vint_size(point_payload.len() as u64));
        cue_points.extend_from_slice(&point_payload);
    }
    let mut cues = build_ebml_id(0x1C53_BB6B);
    cues.extend_from_slice(&build_vint_size(cue_points.len() as u64));
    cues.extend_from_slice(&cue_points);
    let mut cluster_head = build_ebml_id(0x1F43_B675);
    cluster_head.extend_from_slice(&build_vint_size(cluster_stride as u64));

    let mut segment_payload = info;
    segment_payload.extend_from_slice(&cues);
    segment_payload.extend_from_slice(&cluster_head);
    let mut segment = build_ebml_id(0x1853_8067);
    segment.extend_from_slice(&[0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]);
    segment.extend_from_slice(&segment_payload);

    let mut out = ebml;
    out.extend_from_slice(&segment);
    out
}

#[test]
fn time_suffix_matches_upstream_format() {
    assert_eq!(build_time_suffix(0.0, 0.0), "");
    assert_eq!(build_time_suffix(3.0, 6.0), "[00m03s-00m06s]");
    assert_eq!(build_time_suffix(65.0, 3661.0), "[01m05s-61m01s]");
}

#[test]
fn test_build_header_from_ftyp_and_moov() {
    let seg = build_mp4_segment_range(SAMPLE, 60.0, 65.0).unwrap();
    assert_eq!(&seg.patched_header[..4], &[0, 0, 0, 28]);
    assert_eq!(&seg.patched_header[4..8], b"ftyp");
    let boxes = parse_mp4_boxes(SAMPLE);
    let (moov_offset, moov_size) = boxes.get(b"moov").copied().unwrap();
    let moov_end = moov_offset + moov_size;
    assert_eq!(seg.patched_header.len(), moov_end);
}

#[test]
fn test_build_range_for_whole_video() {
    let seg = build_mp4_segment_range(SAMPLE, 0.0, 731.0).unwrap();
    let boxes = parse_mp4_boxes(SAMPLE);
    let (sidx_offset, sidx_size) = boxes.get(b"sidx").copied().unwrap();
    let data_start = (sidx_offset + sidx_size) as u64;
    assert_eq!(seg.seg_start, data_start);
    assert_eq!(seg.seg_end, 6_744_153);
}

#[test]
fn test_build_range_for_first_seconds() {
    let seg = build_mp4_segment_range(SAMPLE, 0.0, 5.0).unwrap();
    let boxes = parse_mp4_boxes(SAMPLE);
    let (sidx_offset, sidx_size) = boxes.get(b"sidx").copied().unwrap();
    let data_start = (sidx_offset + sidx_size) as u64;
    assert_eq!(seg.seg_start, data_start);
    assert!(seg.seg_end - seg.seg_start < 100_000);
}

#[test]
fn test_build_range_for_last_seconds() {
    let seg = build_mp4_segment_range(SAMPLE, 726.0, 731.0).unwrap();
    assert_eq!(seg.seg_end, 6_744_153);
    assert!(seg.seg_end - seg.seg_start < 100_000);
}

#[test]
fn test_parse_progressive_mp4_head_moov() {
    let mp4 = build_progressive_mp4(true, 0);
    let head = &mp4[..65536.min(mp4.len())];
    assert_eq!(
        find_moov_range(head, mp4.len() as i64),
        Some((Vec::new(), 0, 0))
    );

    let index = parse_container_index(head).unwrap();
    assert_eq!(index.format, "mp4");
    approx(index.duration, 10.0);

    let seg = build_segment_range(head, &index, 3.0, 6.0).unwrap();
    approx(seg.seg_start_time, 2.0);

    let mut assembled = seg.patched_header.clone();
    assembled.extend_from_slice(&mp4[seg.seg_start as usize..seg.seg_end as usize]);
    let top_boxes = parse_box_list(&assembled, 0, None);
    let top_types: HashSet<[u8; 4]> = top_boxes.iter().map(|item| item.box_type).collect();
    assert!(top_types.contains(b"ftyp"));
    assert!(top_types.contains(b"moov"));
    assert!(top_types.contains(b"mdat"));

    let moov = top_boxes
        .iter()
        .find(|item| item.box_type == *b"moov")
        .unwrap();
    let trak = parse_box_list(&assembled, moov.body_start, Some(moov.end))
        .into_iter()
        .find(|item| item.box_type == *b"trak")
        .unwrap();
    let mdia = parse_box_list(&assembled, trak.body_start, Some(trak.end))
        .into_iter()
        .find(|item| item.box_type == *b"mdia")
        .unwrap();
    let minf = parse_box_list(&assembled, mdia.body_start, Some(mdia.end))
        .into_iter()
        .find(|item| item.box_type == *b"minf")
        .unwrap();
    let stbl = parse_box_list(&assembled, minf.body_start, Some(minf.end))
        .into_iter()
        .find(|item| item.box_type == *b"stbl")
        .unwrap();
    let stco = parse_box_list(&assembled, stbl.body_start, Some(stbl.end))
        .into_iter()
        .find(|item| item.box_type == *b"stco")
        .unwrap();
    let first_chunk_offset = read_u32(&assembled, stco.body_start + 8).unwrap() as usize;
    assert_eq!(
        &assembled[first_chunk_offset..first_chunk_offset + 7],
        b"VID_02_"
    );
}

#[test]
fn test_parse_progressive_mp4_tail_moov() {
    let mp4 = build_progressive_mp4(false, 80_000);
    let head = &mp4[..65536.min(mp4.len())];
    let (prefix, offset, length) = find_moov_range(head, mp4.len() as i64).unwrap();
    assert_eq!(&prefix[..8], &mp4[..8]);
    assert!(offset > 65536);
    assert_eq!(offset + length, mp4.len() as u64);

    let mut header_data = prefix;
    header_data.extend_from_slice(&mp4[offset as usize..(offset + length) as usize]);
    let index = parse_container_index(&header_data).unwrap();
    assert_eq!(index.format, "mp4");
    approx(index.duration, 10.0);

    let seg = build_segment_range(&header_data, &index, 4.0, 7.0).unwrap();
    approx(seg.seg_start_time, 4.0);
    let mut assembled = seg.patched_header.clone();
    assembled.extend_from_slice(&mp4[seg.seg_start as usize..seg.seg_end as usize]);
    assert!(assembled.windows(7).any(|window| window == b"VID_04_"));
    assert!(!assembled[seg.patched_header.len()..]
        .windows(7)
        .any(|window| window == b"VID_00_"));
}

#[test]
fn test_parse_fragmented_mp4_large_sidx_beyond_head_probe() {
    let header = build_fragmented_mp4_header(6000, 10_000, 2000);
    assert!(header.len() > 65536);
    let total_size = header.len() as i64 + 6000 * 10_000;

    let head = &header[..65536];
    assert!(parse_container_index(head).is_none());

    let (prefix, offset, length) = find_moov_range(head, total_size).unwrap();
    assert_eq!(prefix, head);
    assert_eq!(offset, 65536);
    assert_eq!(offset + length, header.len() as u64 - 8);

    let mut full_header = prefix;
    full_header.extend_from_slice(&header[offset as usize..(offset + length) as usize]);
    assert_eq!(
        find_moov_range(&full_header, total_size),
        Some((Vec::new(), 0, 0))
    );

    let index = parse_container_index(&full_header).unwrap();
    assert_eq!(index.format, "fmp4");
    approx(index.duration, 12000.0);

    let seg = build_segment_range(&full_header, &index, 3600.0, 3660.0).unwrap();
    approx(seg.seg_start_time, 3600.0);
    assert_eq!(seg.seg_end - seg.seg_start, 30 * 10_000);
}

#[test]
fn test_parse_webm_large_cues_beyond_head_probe() {
    let header = build_webm_header_with_cues(5000, 50_000, 2000);
    assert!(header.len() > 65536);
    let total_size = header.len() as i64 + 5000 * 50_000;

    let head = &header[..65536];
    assert!(parse_container_index(head).is_none());

    let (prefix, offset, length) = find_moov_range(head, total_size).unwrap();
    assert_eq!(prefix, head);
    assert_eq!(offset, 65536);
    assert!(offset + length <= header.len() as u64);

    let mut full_header = prefix;
    full_header.extend_from_slice(&header[offset as usize..(offset + length) as usize]);
    assert_eq!(
        find_moov_range(&full_header, total_size),
        Some((Vec::new(), 0, 0))
    );

    let index = parse_container_index(&full_header).unwrap();
    assert_eq!(index.format, "webm");
    approx(index.duration, 10000.0);

    let seg = build_segment_range(&full_header, &index, 3600.0, 3660.0).unwrap();
    approx(seg.seg_start_time, 3600.0);
    assert_eq!(seg.seg_end - seg.seg_start, 31 * 50_000);
}
