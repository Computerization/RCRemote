use super::{PathObservation::*, *};

const INTERVAL: Duration = Duration::from_millis(500);
const FLAT: [u64; WINDOW_SAMPLES] = [700, 750, 680, 810, 780, 700, 760];
const NO_LOSS: [u64; WINDOW_SAMPLES - 1] = [0; WINDOW_SAMPLES - 1];

fn established_stats(min_rtt_us: u64) -> ConnectionStats {
    let mut stats = ConnectionStats::default();
    stats.path.min_rtt = Duration::from_micros(min_rtt_us);
    stats.path.rtt = stats.path.min_rtt;
    stats.path.sent_packets = 10_000;
    stats.path.lost_packets = 120;
    stats.frame_rx.acks = 4_000;
    stats
}

fn advance(stats: &mut ConnectionStats, rtt_us: u64, sent: u64, lost: u64, acks: u64) {
    stats.path.rtt = Duration::from_micros(rtt_us);
    stats.path.sent_packets += sent;
    stats.path.lost_packets += lost;
    stats.path.congestion_events += u64::from(lost > 0);
    stats.frame_rx.acks += acks;
}

fn replay(
    rtts_us: &[u64],
    min_rtt_us: u64,
    losses: [u64; WINDOW_SAMPLES - 1],
    sent_per_interval: u64,
    acks_per_interval: u64,
) -> PathObservation {
    let mut observer = PathObserver::new(INTERVAL);
    let mut at = Instant::now();
    let mut stats = established_stats(min_rtt_us);
    stats.path.rtt = Duration::from_micros(rtts_us[0]);
    let mut result = observer.observe(at, &stats);
    for (&rtt_us, lost) in rtts_us[1..].iter().zip(losses) {
        at += INTERVAL;
        advance(
            &mut stats,
            rtt_us,
            sent_per_interval,
            lost,
            acks_per_interval,
        );
        result = observer.observe(at, &stats);
    }
    result
}

#[test]
fn deterministic_trace_confusion_matrix() {
    let active = |rtts: &[u64], losses| replay(rtts, 500, losses, 96, 32);
    let cases = [
        (
            "sub-ms baseline, ramp without loss",
            RisingQueue,
            active(&[500, 1200, 2100, 3100, 4000, 5000, 6300], NO_LOSS),
        ),
        (
            "jitter and dispersed loss during ramp",
            RisingQueue,
            active(
                &[700, 1900, 1500, 3700, 3300, 5200, 4900],
                [2, 0, 3, 0, 5, 0],
            ),
        ),
        (
            "ramp and delayed loss batch larger than the interval send count",
            RisingQueue,
            active(
                &[500, 500, 2000, 2300, 3900, 3900, 4000],
                [0, 0, 0, 0, 140, 0],
            ),
        ),
        (
            "ramp from a higher RTT baseline",
            RisingQueue,
            replay(
                &[78_000, 79_000, 83_500, 90_000, 90_600, 96_400, 101_000],
                78_000,
                NO_LOSS,
                96,
                32,
            ),
        ),
        (
            "isolated loss and stable RTT",
            LossWithoutQueueGrowth,
            active(&FLAT, [0, 0, 0, 1, 0, 0]),
        ),
        (
            "dispersed losses and stable RTT",
            LossWithoutQueueGrowth,
            active(&FLAT, [0, 2, 1, 0, 4, 2]),
        ),
        (
            "loss burst at a standing RTT plateau",
            LossWithoutQueueGrowth,
            active(&[8000; WINDOW_SAMPLES], [0, 0, 24, 0, 0, 0]),
        ),
        (
            "loss during falling RTT",
            LossWithoutQueueGrowth,
            active(
                &[7000, 5600, 5100, 3500, 2400, 1500, 700],
                [2, 1, 0, 0, 0, 0],
            ),
        ),
        (
            "loss at a single RTT step",
            LossWithoutQueueGrowth,
            active(&[750, 720, 730, 6500, 6500, 6600, 6500], [0, 0, 4, 0, 0, 0]),
        ),
        (
            "steady traffic with historical loss",
            NoSignal,
            active(&FLAT, NO_LOSS),
        ),
        (
            "one isolated RTT spike",
            NoSignal,
            active(&[700, 720, 700, 9000, 720, 710, 750], NO_LOSS),
        ),
        (
            "oscillating RTT",
            NoSignal,
            active(&[600, 3800, 620, 3900, 640, 3700, 660], NO_LOSS),
        ),
        (
            "small drift at high baseline RTT",
            NoSignal,
            replay(
                &[80_000, 81_000, 82_000, 83_000, 84_000, 85_000, 86_000],
                80_000,
                NO_LOSS,
                96,
                32,
            ),
        ),
        (
            "six snapshots before the window is full",
            InsufficientData,
            active(&FLAT[..6], [0, 0, 4, 0, 1, 0]),
        ),
        (
            "idle connection",
            InsufficientData,
            replay(&FLAT, 500, NO_LOSS, 0, 0),
        ),
        (
            "sparse traffic",
            InsufficientData,
            replay(&FLAT, 500, NO_LOSS, 2, 1),
        ),
        (
            "sending and loss declarations with no ACK activity",
            InsufficientData,
            replay(&FLAT, 500, [1; 6], 96, 0),
        ),
    ];
    let labels = [
        RisingQueue,
        LossWithoutQueueGrowth,
        NoSignal,
        InsufficientData,
    ];
    let label_index = |value| labels.iter().position(|&label| label == value).unwrap();
    let mut counts = [[0; 4]; 4];
    for (name, expected, actual) in cases {
        println!("{name}: expected {expected:?}, observed {actual:?}");
        counts[label_index(expected)][label_index(actual)] += 1;
    }
    println!("Rows expected, columns observed, both {labels:?}: {counts:?}");
    for (name, expected, actual) in cases {
        assert_eq!(actual, expected, "{name}");
    }
}

#[test]
fn a_falling_minimum_does_not_create_a_rising_queue() {
    let cadence = Duration::from_secs(2);
    let mut observer = PathObserver::new(cadence);
    let mut stats = established_stats(6000);
    let start = Instant::now();
    for index in 0..7 {
        stats.path.min_rtt = Duration::from_micros(6000 - 800 * u64::from(index));
        advance(&mut stats, 6500, 96, 0, 32);
        let result = observer.observe(start + cadence * index, &stats);
        let expected = if index < 6 {
            InsufficientData
        } else {
            NoSignal
        };
        assert_eq!(result, expected);
    }
}

#[test]
fn loss_ages_out_as_the_window_advances() {
    let mut observer = PathObserver::new(INTERVAL);
    let mut stats = established_stats(500);
    let start = Instant::now();
    assert_eq!(observer.observe(start, &stats), InsufficientData);
    for index in 1..=7 {
        advance(&mut stats, 700, 96, u64::from(index == 1), 32);
        let expected = match index {
            1..=5 => InsufficientData,
            6 => LossWithoutQueueGrowth,
            _ => NoSignal,
        };
        assert_eq!(observer.observe(start + INTERVAL * index, &stats), expected);
    }
}

#[test]
fn gaps_and_discontinuities_restart_the_window() {
    let mut observer = PathObserver::new(INTERVAL);
    let mut stats = established_stats(500);
    let start = Instant::now();
    let complete_window = |observer: &mut PathObserver, stats: &mut ConnectionStats, mut at| {
        for index in 1..=6 {
            at += INTERVAL;
            advance(stats, 700, 96, 0, 32);
            let expected = if index < 6 {
                InsufficientData
            } else {
                NoSignal
            };
            assert_eq!(observer.observe(at, stats), expected);
        }
        at
    };

    observer.observe(start, &stats);
    let end = complete_window(&mut observer, &mut stats, start);
    advance(&mut stats, 700, 96, 0, 32);
    assert_eq!(observer.observe(end, &stats), InsufficientData);
    let end = complete_window(&mut observer, &mut stats, end);

    advance(&mut stats, 700, 96, 0, 32);
    let after_gap = end + INTERVAL * 4;
    assert_eq!(observer.observe(after_gap, &stats), InsufficientData);
    let end = complete_window(&mut observer, &mut stats, after_gap);
    advance(&mut stats, 700, 96, 0, 32);
    stats.path.lost_packets = 1;
    assert_eq!(observer.observe(end + INTERVAL, &stats), InsufficientData);
}
