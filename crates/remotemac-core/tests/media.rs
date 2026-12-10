//! The audio buffer, and the bitrate's reaction to the network (RemoteMacKit's `MediaTests`,
//! less the codec, which is tested where the codec is: `remotemac-macos`).

use remotemac_core::audio::SampleFifo;
use remotemac_core::*;

/// Feeds a sine wave in 5 ms packets at `producer_rate` while a device pulls 512-frame buffers
/// at 48 kHz, and returns the output plus buffer stats.
fn run(seconds: f64, producer_rate: f64, loss_every: Option<u32>) -> (Vec<f32>, JitterStats) {
    let jb = AudioJitterBuffer::new(1, 30.0);
    let mut out = Vec::new();
    let mut phase = 0.0f64;
    let mut seq = 0u32;
    let mut produced = 0.0; // producer time in seconds
    let mut packet = [0f32; 240];
    let mut block = [0f32; 512];
    let pulls = (seconds * 48_000.0 / 512.0) as usize;
    for p in 0..pulls {
        let device_time = p as f64 * 512.0 / 48_000.0;
        // Producer emits a packet every 240 frames of *its* clock.
        while produced <= device_time {
            for sample in packet.iter_mut() {
                *sample = phase.sin() as f32;
                phase += 2.0 * std::f64::consts::PI * 440.0 / 48_000.0;
            }
            if loss_every.is_none_or(|n| seq % n != n - 1) {
                jb.push_f32(seq, &packet);
            }
            seq += 1;
            produced += 240.0 / producer_rate;
        }
        jb.pull(&mut block);
        out.extend_from_slice(&block);
    }
    (out, jb.stats())
}

/// Largest sample-to-sample jump after start-up. A clean 440 Hz sine at 48 kHz moves at most ~0.058 per sample.
fn max_step(x: &[f32], from: usize) -> f32 {
    (from.max(1)..x.len()).map(|i| (x[i] - x[i - 1]).abs()).fold(0.0, f32::max)
}

#[test]
fn steady_stream_plays_cleanly() {
    let (out, stats) = run(10.0, 48_000.0, None);
    assert_eq!(stats.underruns, 0);
    assert_eq!(stats.overflows, 0);
    assert!(max_step(&out, 9600) < 0.07);
    assert!((stats.buffered_ms - 30.0).abs() <= 12.0, "{stats:?}");
}

#[test]
fn fast_producer_clock_is_absorbed_without_glitches() {
    // Sender's crystal runs 0.1% fast: without correction the buffer would grow 1 ms every second.
    let (out, stats) = run(60.0, 48_048.0, None);
    assert_eq!(stats.underruns, 0);
    assert_eq!(stats.overflows, 0, "drift must be handled by rate adjustment, not by dropping audio");
    assert!(stats.buffered_ms < 60.0);
    assert!(max_step(&out, 9600) < 0.07);
}

#[test]
fn slow_producer_clock_is_absorbed_without_glitches() {
    let (out, stats) = run(60.0, 47_952.0, None);
    assert_eq!(stats.underruns, 0);
    assert!(stats.buffered_ms > 8.0);
    assert!(max_step(&out, 9600) < 0.07);
}

#[test]
fn packet_loss_keeps_timeline_and_counts_loss() {
    let (_, stats) = run(5.0, 48_000.0, Some(50));
    assert!(stats.lost_packets > 10);
    assert_eq!(stats.underruns, 0, "a lost packet is replaced by silence, not an underrun");
    assert!((stats.buffered_ms - 30.0).abs() <= 12.0, "{stats:?}");
}

#[test]
fn recovers_after_producer_stops() {
    let jb = AudioJitterBuffer::new(2, 20.0);
    let packet = [0.5f32; 480];
    let mut block = [1f32; 1024];
    for s in 0..10 {
        jb.push_f32(s, &packet);
    }
    for _ in 0..20 {
        jb.pull(&mut block);
    }
    assert!(block.iter().all(|&v| v == 0.0), "silence once drained");
    assert_eq!(jb.stats().underruns, 1);
    // Old/duplicate sequence numbers are ignored; fresh ones restart playback.
    jb.push_f32(3, &packet);
    assert_eq!(jb.stats().buffered_ms, 0.0);
    for s in 10..30 {
        jb.push_f32(s, &packet);
    }
    jb.pull(&mut block);
    assert_eq!(block[0], 0.5);
}

#[test]
fn overflow_when_consumer_stalls_keeps_newest_audio() {
    let jb = AudioJitterBuffer::new(1, 30.0);
    for s in 0..400u32 {
        // 2 s into a 1 s buffer
        jb.push_f32(s, &[s as f32; 240]);
    }
    assert!(jb.stats().overflows > 0);
    let mut block = [0f32; 240];
    jb.pull(&mut block);
    assert!(block[0] > 190.0, "should resume near the live edge, not a second behind: {}", block[0]);
}

#[test]
fn a_long_gap_or_a_reset_starts_buffering_again() {
    let jb = AudioJitterBuffer::new(1, 20.0);
    let mut block = [9f32; 240];
    for s in 0..8 {
        jb.push_f32(s, &[1.0; 240]);
    }
    jb.pull(&mut block);
    assert_eq!(block[0], 1.0);
    // Forty packets never came: what was waiting belongs to the past.
    jb.push_f32(48, &[2.0; 240]);
    assert_eq!(jb.stats().lost_packets, 40);
    jb.pull(&mut block);
    assert!(block.iter().all(|&v| v == 0.0), "waiting to fill again");
    for s in 49..56 {
        jb.push_f32(s, &[2.0; 240]);
    }
    jb.pull(&mut block);
    assert_eq!(block[0], 2.0);
    jb.reset();
    assert_eq!(jb.stats().buffered_ms, 0.0);
    jb.pull(&mut block);
    assert!(block.iter().all(|&v| v == 0.0));
    // After a reset any sequence number will do.
    for s in 0..8 {
        jb.push_f32(s, &[3.0; 240]);
    }
    jb.pull(&mut block);
    assert_eq!(block[0], 3.0);
}

/// One thread pushing, another pulling, as in the app: every sample that comes out is one that
/// went in, and in order.
#[test]
fn pushing_and_pulling_on_two_threads() {
    let jb = std::sync::Arc::new(AudioJitterBuffer::new(1, 20.0));
    let producer = {
        let jb = jb.clone();
        std::thread::spawn(move || {
            let mut next = 1.0f32;
            for seq in 0..2000u32 {
                let packet: Vec<f32> = (0..240).map(|i| next + i as f32).collect();
                next += 240.0;
                jb.push_f32(seq, &packet);
                if seq % 4 == 0 {
                    std::thread::sleep(std::time::Duration::from_micros(200));
                }
            }
        })
    };
    let mut last = 0.0f32;
    let mut heard = 0usize;
    let mut block = [0f32; 256];
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while (!producer.is_finished() || jb.stats().buffered_ms > 0.0) && std::time::Instant::now() < deadline {
        jb.pull(&mut block);
        for &v in &block {
            if v == 0.0 {
                continue; // silence while it fills
            }
            // Samples are whole numbers that only go up; between two of them (rate correction
            // interpolates) is fine, backwards is not.
            assert!(v >= last, "{v} after {last}");
            last = v;
            heard += 1;
        }
        std::thread::sleep(std::time::Duration::from_micros(50));
    }
    producer.join().unwrap();
    assert!(heard > 10_000, "heard {heard}");
}

#[test]
fn int16_round_trip_through_packetizer() {
    let mut packetizer = PcmPacketizer::new(2);
    let jb = AudioJitterBuffer::new(2, 20.0); // exactly what we push, so no rate correction kicks in
    let mut seq = 0u32;
    let mut stamps = Vec::new();
    let input: Vec<f32> = (0..1000).flat_map(|f| [f as f32 / 1000.0, -(f as f32) / 1000.0]).collect();
    // Odd-sized appends must still produce exact 240-frame packets.
    let mut offset = 0;
    for chunk in [100, 333, 7, 560] {
        packetizer.append_interleaved(&input[offset * 2..(offset + chunk) * 2], |data, ts| {
            assert_eq!(data.len(), 240 * 2 * 2);
            stamps.push(ts);
            jb.push_i16(seq, data);
            seq += 1;
        });
        offset += chunk;
    }
    assert_eq!(stamps, [0, 240, 480, 720]);
    let mut out = [9f32; 900 * 2];
    jb.pull(&mut out);
    for f in (0..900).step_by(37) {
        assert!((out[f * 2] - f as f32 / 1000.0).abs() < 0.0001);
        assert!((out[f * 2 + 1] + f as f32 / 1000.0).abs() < 0.0001);
    }
}

#[test]
fn planar_downmix_to_mono() {
    let mut p = PcmPacketizer::with(1, 4);
    let mut packets: Vec<Vec<u8>> = Vec::new();
    let (l, r) = ([1.0f32, 1.0, 0.0, 0.0], [0.0f32, 1.0, 0.0, -1.0]);
    p.append_planar(&[&l, &r], 4, |d, _| packets.push(d.to_vec()));
    let samples: Vec<i16> = packets[0].chunks(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
    assert_eq!(samples, [16384, 32767, 0, -16384]);
}

#[test]
fn sample_fifo_hands_samples_across_in_order_and_drops_what_does_not_fit() {
    let fifo = SampleFifo::new(8);
    assert_eq!(fifo.push(&[1.0, 2.0, 3.0, 4.0, 5.0]), 5);
    assert_eq!(fifo.len(), 5);
    let mut out = [0f32; 3];
    assert_eq!(fifo.pop(&mut out), 3);
    assert_eq!(out, [1.0, 2.0, 3.0]);
    assert_eq!(fifo.push(&[6.0, 7.0, 8.0, 9.0, 10.0, 11.0, 12.0, 13.0]), 6, "full: the rest is dropped");
    let mut rest = [0f32; 16];
    assert_eq!(fifo.pop(&mut rest), 8);
    assert_eq!(rest[..8], [4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 11.0]);
    assert!(fifo.is_empty());
}

// ---------------------------------------------------------------- bitrate

#[test]
fn bitrate_controller_backs_off_fast_and_probes_gently_past_the_rate_that_hurt() {
    let mut c = BitrateController::new(30_000_000, 2_000_000, 40_000_000);
    assert_eq!(c.update(0.01, 20.0, 0.0), None, "neither congested nor clear: hold");
    assert_eq!(c.update(0.06, 0.0, 1.0), Some(24_000_000));
    assert_eq!(c.update(0.06, 0.0, 1.2), None, "one cut per reaction time");
    assert_eq!(c.update(0.0, 200.0, 2.0), Some(14_400_000), "heavy queueing cuts harder");
    assert_eq!(c.update(0.0, 0.0, 3.0), None, "wait before probing up again");
    // The path last showed trouble at 24 Mbps. Once clear: quickly back to just under that, a
    // pause there, then small steps past it.
    let knee = 24_000_000.0;
    let mut steps: Vec<(f64, i64, i64)> = Vec::new();
    let mut t = 4.5;
    let mut last = c.current();
    while c.current() < 40_000_000 && t < 200.0 {
        if let Some(n) = c.update(0.0, 1.0, t) {
            assert!(n > last);
            steps.push((t, last, n));
            last = n;
        }
        t += 0.2;
    }
    assert_eq!(c.current(), 40_000_000);
    for &(time, from, to) in &steps {
        if (from as f64) < knee * 0.85 {
            assert!((to as f64) < from as f64 * 1.15 + 250_001.0);
        } else {
            assert!(time > 12.0, "sits below the rate that hurt for a while before trying it again");
            assert!((to as f64) < from as f64 * 1.02 + 50_001.0, "and then only creeps past it");
        }
    }
    let back_near_knee = steps.iter().find(|s| s.2 as f64 >= knee * 0.85).unwrap();
    assert!(back_near_knee.0 < 7.0, "most of the lost rate is back within seconds");
    assert!(steps.iter().filter(|s| s.1 as f64 >= knee * 0.85).count() > 10);
    for i in 0..100 {
        c.update(0.5, 500.0, 300.0 + i as f64);
    }
    assert_eq!(c.current(), 2_000_000);
}

#[test]
fn bitrate_controller_ramps_quickly_on_a_clear_path_and_forgets_old_trouble() {
    // A new session on a good link: from the cautious start to a 100 Mbps ceiling in a few seconds.
    let mut c = BitrateController::new(20_000_000, 2_000_000, 100_000_000);
    let mut t = 0.0;
    while c.current() < 100_000_000 && t < 60.0 {
        c.update(0.0, 2.0, t);
        t += 0.26;
    }
    assert!(t < 8.0);
    // One bad moment…
    assert_eq!(c.update(0.05, 0.0, 100.0), Some(80_000_000));
    // …holds it near 100 Mbps for a while, but a minute later it says nothing about the path any more.
    assert_eq!(c.update(0.0, 2.0, 101.0), None, "too soon after the cut");
    t = 170.0;
    let mut increases = Vec::new();
    let mut last = c.current();
    while c.current() < 100_000_000 && t < 200.0 {
        if let Some(n) = c.update(0.0, 2.0, t) {
            increases.push(n as f64 / last as f64);
            last = n;
        }
        t += 0.26;
    }
    assert_eq!(c.current(), 100_000_000);
    assert!(t < 172.0, "old trouble is forgotten: full-size steps again");
    assert!(increases[0] > 1.1);
    // A lower ceiling (smaller picture, viewer setting) takes effect at once.
    c.set_maximum(30_000_000);
    assert_eq!(c.current(), 30_000_000);
}

#[test]
fn delay_estimator_measures_queueing_above_baseline() {
    let mut e = DelayEstimator::new(10.0);
    for i in 0..200 {
        e.add(12.0 + (i % 3) as f64, i as f64 * 0.016);
    }
    assert!(e.excess_ms() < 3.0);
    assert!((e.baseline_ms() - 12.0).abs() < 0.01);
    for i in 200..300 {
        e.add(80.0, i as f64 * 0.016);
    }
    assert!(e.excess_ms() > 50.0);
}

#[test]
fn rolling_stat_keeps_the_last_samples() {
    let mut s = RollingStat::new(4);
    assert_eq!((s.mean(), s.max(), s.percentile(0.5)), (0.0, 0.0, 0.0));
    for v in [10.0, 1.0, 2.0, 3.0, 4.0] {
        s.add(v);
    }
    assert_eq!(s.mean(), 2.5);
    assert_eq!((s.min(), s.max()), (1.0, 4.0));
    assert_eq!(s.percentile(0.5), 3.0);
    assert_eq!(s.percentile(0.99), 4.0);
}
