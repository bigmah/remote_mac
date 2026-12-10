//! Putting frames back together (RemoteMacKit's `FrameAssemblerTests`).

use remotemac_core::*;

fn frame(id: usize, size: usize) -> Vec<u8> {
    (0..size).map(|i| (i.wrapping_mul(31).wrapping_add(id)) as u8).collect()
}

fn packets(id: u32, size: usize, key: bool) -> Vec<Vec<u8>> {
    VideoPacketizer::packetize(&frame(id as usize, size), id, key, 100)
}

fn feed(a: &mut FrameAssembler, packets: &[Vec<u8>], now: f64) {
    for p in packets {
        a.ingest(p, now);
    }
}

fn ids(out: &AssemblerOutput) -> Vec<u32> {
    out.frames.iter().map(|f| f.id).collect()
}

fn nack(frame_id: u32, indices: &[u16]) -> Vec<NackEntry> {
    vec![NackEntry { frame_id, indices: indices.to_vec() }]
}

#[test]
fn in_order_delivery() {
    let mut a = FrameAssembler::new();
    let mut delivered = Vec::new();
    let mut t = 0.0;
    for id in 0..20u32 {
        for p in packets(id, 950, id == 0) {
            a.ingest(&p, t);
            t += 0.0001;
        }
        let out = a.process(t);
        assert!(out.nacks.is_empty());
        assert!(!out.need_keyframe);
        for f in out.frames {
            assert_eq!(f.data, frame(f.id as usize, 950));
            delivered.push(f.id);
        }
        t += 0.016;
    }
    assert_eq!(delivered, (0..20).collect::<Vec<u32>>());
}

#[test]
fn empty_and_single_packet_frames() {
    let mut a = FrameAssembler::new();
    a.ingest(&VideoPacketizer::packetize(&[1, 2, 3], 0, true, VideoPacketizer::DEFAULT_MAX_PAYLOAD)[0], 0.0);
    a.ingest(&VideoPacketizer::packetize(&[], 1, false, VideoPacketizer::DEFAULT_MAX_PAYLOAD)[0], 0.0);
    let out = a.process(0.0);
    assert_eq!(out.frames.iter().map(|f| f.data.clone()).collect::<Vec<_>>(), vec![vec![1, 2, 3], vec![]]);
}

#[test]
fn delta_frames_before_first_keyframe_are_not_delivered() {
    let mut a = FrameAssembler::new();
    feed(&mut a, &packets(5, 300, false), 0.0);
    let out = a.process(0.0);
    assert!(out.frames.is_empty());
    assert!(out.need_keyframe);
    // The keyframe request is rate limited.
    assert!(!a.process(0.01).need_keyframe);
    assert!(a.process(1.0).need_keyframe);
    feed(&mut a, &packets(9, 300, true), 1.0);
    assert_eq!(ids(&a.process(1.0)), [9]);
}

#[test]
fn no_keyframe_request_while_first_keyframe_is_arriving() {
    let mut a = FrameAssembler::new();
    let key = packets(0, 5000, true);
    let mut t = 0.0;
    for p in &key[..key.len() - 1] {
        a.ingest(p, t);
        assert!(!a.process(t).need_keyframe);
        t += 0.0002;
    }
    a.ingest(key.last().unwrap(), t);
    assert_eq!(a.process(t).frames.len(), 1);
}

#[test]
fn lost_fragment_is_nacked_once_newer_frame_arrives_and_repaired() {
    let mut a = FrameAssembler::new();
    feed(&mut a, &packets(0, 300, true), 0.0);
    a.process(0.0);
    let f1 = packets(1, 950, false); // 10 fragments
    for (i, p) in f1.iter().enumerate() {
        if i != 4 {
            a.ingest(p, 0.016);
        }
    }
    // Nothing newer yet and the frame only just went quiet: no NACK.
    assert!(a.process(0.017).nacks.is_empty());
    feed(&mut a, &packets(2, 300, false), 0.018);
    let out = a.process(0.018);
    assert_eq!(out.nacks, nack(1, &[4]));
    assert!(out.frames.is_empty(), "frame 2 must wait for frame 1");
    // Not re-requested before the NACK interval has elapsed.
    assert!(a.process(0.020).nacks.is_empty());
    assert_eq!(a.process(0.040).nacks, nack(1, &[4]));
    a.ingest(&f1[4], 0.041);
    assert_eq!(ids(&a.process(0.041)), [1, 2]);
    assert_eq!(a.stats().packets_nacked, 1);
}

#[test]
fn tail_loss_is_nacked_after_quiet_period() {
    let mut a = FrameAssembler::new();
    let key = packets(0, 950, true);
    feed(&mut a, &key[..key.len() - 2], 0.0);
    assert!(a.process(0.002).nacks.is_empty());
    assert_eq!(a.process(0.010).nacks, nack(0, &[8, 9]));
}

#[test]
fn hole_far_behind_newest_fragment_is_nacked_while_frame_still_arrives() {
    let mut a = FrameAssembler::new();
    let big = packets(0, 4000, true); // 40 fragments
    let mut t = 0.0;
    let mut nacks = Vec::new();
    for (i, p) in big.iter().enumerate() {
        if i == 3 {
            continue;
        }
        a.ingest(p, t);
        nacks.extend(a.process(t).nacks);
        t += 0.0001;
        if i == 20 {
            break;
        }
    }
    assert_eq!(nacks, nack(0, &[3]));
}

#[test]
fn wholly_lost_frame_is_requested_in_full() {
    let mut a = FrameAssembler::new();
    feed(&mut a, &packets(0, 300, true), 0.0);
    a.process(0.0);
    feed(&mut a, &packets(2, 300, false), 0.032);
    assert_eq!(a.process(0.032).nacks, nack(1, &[]));
    feed(&mut a, &packets(1, 300, false), 0.036);
    assert_eq!(ids(&a.process(0.036)), [1, 2]);
}

#[test]
fn heartbeat_reveals_lost_final_frame_after_grace_period() {
    let mut a = FrameAssembler::new();
    feed(&mut a, &packets(0, 300, true), 0.0);
    a.process(0.0);
    a.note_sender_latest_frame(1); // frame 1 was sent but nothing of it arrived, and nothing follows
    assert!(a.process(0.100).nacks.is_empty(), "may still be in flight");
    assert_eq!(a.process(0.130).nacks, nack(1, &[]));
}

#[test]
fn gives_up_and_resynchronises_on_keyframe() {
    let mut a = FrameAssembler::new();
    feed(&mut a, &packets(0, 300, true), 0.0);
    a.process(0.0);
    let mut t = 0.016;
    let mut asked = false;
    for id in 2..40u32 {
        // frame 1 never arrives
        feed(&mut a, &packets(id, 300, false), t);
        let out = a.process(t);
        assert!(out.frames.is_empty());
        if out.need_keyframe {
            asked = true;
            break;
        }
        t += 0.016;
    }
    assert!(asked);
    assert!(t < 0.45);
    feed(&mut a, &packets(50, 300, true), t);
    feed(&mut a, &packets(51, 300, false), t);
    assert_eq!(ids(&a.process(t)), [50, 51]);
}

#[test]
fn complete_keyframe_skips_past_stalled_frames() {
    let mut a = FrameAssembler::new();
    feed(&mut a, &packets(0, 300, true), 0.0);
    a.process(0.0);
    feed(&mut a, &packets(2, 300, false), 0.02); // 1 missing
    feed(&mut a, &packets(3, 300, true), 0.03);
    let out = a.process(0.03);
    assert_eq!(ids(&out), [3]);
    assert!(!out.need_keyframe);
}

#[test]
fn duplicates_and_late_packets_are_harmless() {
    let mut a = FrameAssembler::new();
    let k = packets(0, 500, true);
    feed(&mut a, &k, 0.0);
    feed(&mut a, &k, 0.0);
    assert_eq!(a.process(0.0).frames.len(), 1);
    feed(&mut a, &k, 0.1); // late retransmits
    let out = a.process(0.1);
    assert!(out.frames.is_empty() && out.nacks.is_empty() && !out.need_keyframe);
    // Garbage must not crash or corrupt state.
    a.ingest(&[1, 0, 0], 0.1);
    a.ingest(&[1, 0, 0, 0, 0, 9, 0, 5, 0, 2, 1], 0.1); // index >= count
    assert!(a.process(0.1).frames.is_empty());
}
