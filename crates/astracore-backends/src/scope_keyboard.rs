//! Native lighting for ASUS Scope II RX (0b05:1ab5): the effects the keyboard runs itself.
//!
//! Wire format reference: OpenRGB's `AsusAuraKeyboardController` (`UpdateDevice`,
//! `UpdateScopeIIRainbowRipple`, `UpdateScopeIIQuicksand`) and its `DeviceUpdateMode`. The
//! keyboard answers every report with a copy of it. Nothing is saved in the keyboard.

use crate::util::{
    await_report, brightness_step, invalid_data, invalid_input, open_hidraw_exchange, write_once,
};
use astracore_discovery::{
    hid,
    hid_descriptor::{HidReportDescriptorInfo, HidReportType},
};
use astracore_types::{Direction, HidDevice, Rgb, UsbId};
use std::{
    io,
    io::{Read, Write},
    path::Path,
    time::Duration,
};

pub const DEVICE: UsbId = UsbId::new(0x0b05, 0x1ab5);
/// The speed in percent that the keyboard is given when none is chosen.
pub const DEFAULT_SPEED: u8 = 88;
/// How long the keyboard may take to confirm a report; it was seen to take 2 ms.
const REPLY_TIME: Duration = Duration::from_millis(500);

/// hidraw requires a zero report-number prefix for unnumbered reports.
type Report = [u8; 65];

/// Built-in effects, by their number in the `51 2C` report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Mode {
    Static = 0,
    Breathing = 1,
    ColorCycle = 2,
    /// Keys light up when they are pressed.
    Reactive = 3,
    /// A gradient moving over the keyboard.
    Rainbow = 4,
    /// Waves starting at each key pressed.
    Ripple = 5,
    StarryNight = 6,
    Quicksand = 7,
    Current = 8,
    RainDrop = 9,
}

impl Mode {
    /// How many colors the effect can use.
    pub const fn max_colors(self) -> usize {
        match self {
            Self::Static | Self::ColorCycle => 1,
            Self::Breathing | Self::Reactive => 2,
            // Two drawing colors and a background.
            Self::StarryNight | Self::Current | Self::RainDrop => 3,
            Self::Quicksand => QUICKSAND_COLORS,
            Self::Rainbow | Self::Ripple => RAINBOW.len(),
        }
    }

    pub const fn has_speed(self) -> bool {
        !matches!(self, Self::Static)
    }

    /// Whether the keyboard can choose the colors itself.
    pub const fn has_random(self) -> bool {
        !matches!(self, Self::Static | Self::ColorCycle | Self::Rainbow)
    }

    /// Where the effect can go, its usual direction first.
    pub const fn directions(self) -> &'static [Direction] {
        match self {
            Self::Rainbow => &[
                Direction::Left,
                Direction::Right,
                Direction::Up,
                Direction::Down,
            ],
            Self::Quicksand => &[Direction::Down, Direction::Up],
            _ => &[],
        }
    }
}

/// Everything the keyboard can be told about an effect.
#[derive(Debug, Clone, Copy)]
pub struct Lighting<'a> {
    pub mode: Mode,
    /// At least one, already scaled to the brightness. Rainbow with a single color shows the
    /// usual rainbow.
    pub colors: &'a [Rgb],
    /// Let the keyboard choose the colors.
    pub random: bool,
    /// 0 (slowest) to 100 (fastest); `None` is the usual speed.
    pub speed: Option<u8>,
    /// `None` is the usual direction.
    pub direction: Option<Direction>,
    /// Percent, for effects that do not use `colors`. The keyboard has five levels.
    pub brightness: u8,
}

const RAINBOW: [Rgb; 7] = [
    [255, 0, 0],
    [255, 128, 0],
    [255, 255, 0],
    [0, 255, 0],
    [0, 255, 255],
    [0, 0, 255],
    [255, 0, 255],
];
const QUICKSAND_COLORS: usize = 6;
const FULL_BRIGHTNESS: u8 = 100;
const COLORS_CHOSEN: u8 = 0;
const COLORS_RANDOM: u8 = 1;
const COLORS_TWO: u8 = 16;

fn direction_code(direction: Direction) -> u8 {
    match direction {
        Direction::Right => 0,
        Direction::Down => 2,
        Direction::Left => 4,
        Direction::Up => 6,
    }
}

/// A report of an effect whose colors take `remaining` more reports after this one.
fn report(mode: Mode, remaining: u8) -> Report {
    let mut report = [0; 65];
    report[1] = 0x51;
    report[2] = 0x2c;
    report[3] = mode as u8;
    report[4] = remaining;
    report
}

/// Colors as the positions (percent) and colors of a gradient.
fn gradient(colors: &[Rgb]) -> Vec<u8> {
    let count = colors.len();
    colors
        .iter()
        .enumerate()
        .flat_map(|(index, [r, g, b])| [(100 * (index + 1) / count) as u8, *r, *g, *b])
        .collect()
}

/// Six layers of sand: the given colors in turn, or shades of a single one.
fn quicksand(colors: &[Rgb]) -> [Rgb; QUICKSAND_COLORS] {
    std::array::from_fn(|layer| match colors {
        [color] => color.map(|channel| {
            (usize::from(channel) * (QUICKSAND_COLORS - layer) / QUICKSAND_COLORS) as u8
        }),
        _ => colors[layer % colors.len()],
    })
}

/// The reports that start an effect.
pub fn reports(lighting: &Lighting) -> io::Result<Vec<Report>> {
    let Lighting {
        mode,
        colors,
        random,
        speed,
        direction,
        brightness,
    } = *lighting;
    if colors.is_empty() || colors.len() > mode.max_colors() {
        return Err(invalid_input(format!(
            "the keyboard effect takes 1-{} colors",
            mode.max_colors()
        )));
    }
    let speed = speed.unwrap_or(DEFAULT_SPEED);
    if brightness > 100 || speed > 100 {
        return Err(invalid_input("brightness and speed must be 0..100"));
    }
    if random && !mode.has_random() {
        return Err(invalid_input("the keyboard effect has no random colors"));
    }
    let direction = match direction {
        Some(direction) if !mode.directions().contains(&direction) => {
            return Err(invalid_input(format!(
                "the keyboard effect does not go {direction}"
            )));
        }
        chosen => chosen.or(mode.directions().first().copied()),
    };
    let own_colors = random
        || match mode {
            Mode::ColorCycle => true,
            Mode::Rainbow => colors.len() == 1,
            _ => false,
        };
    let colors: &[Rgb] = match mode {
        Mode::ColorCycle => &[],
        Mode::Rainbow if own_colors => &RAINBOW,
        _ => colors,
    };

    let start = |remaining| {
        let mut report = report(mode, remaining);
        if mode.has_speed() {
            // The wire value is a delay.
            report[5] = (u16::from(100 - speed) * 255 / 100) as u8;
        }
        report[6] = if own_colors {
            brightness_step(brightness) * 25
        } else {
            FULL_BRIGHTNESS
        };
        report[7] = match (mode, colors) {
            _ if random => COLORS_RANDOM,
            (Mode::Rainbow | Mode::Ripple | Mode::Quicksand, _) => COLORS_CHOSEN,
            (_, [_, second, ..]) if *second != [0; 3] => COLORS_TWO,
            _ => COLORS_CHOSEN,
        };
        report[8] = direction.map_or(0, direction_code);
        report[9] = 2; // the color format of keyboards with a light in every key
        report
    };
    let fill = |mut report: Report, at: usize, bytes: &[u8]| {
        report[at..at + bytes.len()].copy_from_slice(bytes);
        report
    };
    Ok(match mode {
        Mode::Rainbow | Mode::Ripple => {
            let stops = gradient(colors);
            let (first, rest) = stops.split_at(stops.len().min(2 * 4));
            let (second, third) = rest.split_at(rest.len().min(4 * 4));
            let mut header = start(2);
            header[10] = colors.len() as u8;
            vec![
                fill(header, 11, first),
                fill(report(mode, 1), 5, second),
                fill(report(mode, 0), 5, third),
            ]
        }
        Mode::Quicksand => {
            let layers = quicksand(colors);
            let (first, second) = layers.as_flattened().split_at(3 * 3);
            vec![fill(start(1), 10, first), fill(report(mode, 0), 5, second)]
        }
        _ => vec![fill(start(0), 10, colors.as_flattened())],
    })
}

pub fn static_report(rgb: Rgb) -> Report {
    let mut report = report(Mode::Static, 0);
    report[6] = FULL_BRIGHTNESS;
    report[9] = 2;
    report[10..13].copy_from_slice(&rgb);
    report
}

/// Validate the device ID and vendor interface from sysfs. This does not access hidraw.
pub fn inspect(device: &HidDevice, sysfs_root: &Path) -> io::Result<()> {
    if !device.is(DEVICE) {
        return Err(invalid_input("expected Scope II RX 0b05:1ab5"));
    }
    validate_descriptor(&hid::report_descriptor(sysfs_root, &device.device_id)?)
}

fn validate_descriptor(info: &HidReportDescriptorInfo) -> io::Result<()> {
    let valid = !info.uses_report_ids
        && info.reports.len() == 2
        && [HidReportType::Input, HidReportType::Output]
            .iter()
            .all(|kind| {
                info.reports
                    .iter()
                    .any(|report| report.report_type == *kind && report.payload_bits == 512)
            })
        && info
            .fields
            .iter()
            .all(|field| field.usage_page == Some(0xff00));
    if !valid {
        return Err(invalid_data(
            "select the vendor ff00 interface with 64-byte Input/Output reports",
        ));
    }
    Ok(())
}

/// Static color at full brightness; no persistent-save command.
pub fn write_static(device: &HidDevice, sysfs_root: &Path, rgb: Rgb) -> io::Result<()> {
    inspect(device, sysfs_root)?;
    send(&mut open_hidraw_exchange(device)?, &static_report(rgb))
}

/// Start an effect; no persistent-save command.
pub fn write(device: &HidDevice, sysfs_root: &Path, lighting: &Lighting) -> io::Result<()> {
    let reports = reports(lighting)?;
    inspect(device, sysfs_root)?;
    let mut node = open_hidraw_exchange(device)?;
    reports
        .iter()
        .try_for_each(|report| send(&mut node, report))
}

/// Send one report and wait until the keyboard confirms it by sending it back.
fn send(node: &mut (impl Read + Write), report: &Report) -> io::Result<()> {
    write_once(node, report, "keyboard report")?;
    await_report(node, REPLY_TIME, |reply| {
        (reply == &report[1..]).then_some(())
    })?
    .ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "the keyboard did not confirm the lighting report",
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use astracore_discovery::hid_descriptor::parse_hid_report_descriptor;
    fn validate(bytes: &[u8]) -> io::Result<()> {
        validate_descriptor(&parse_hid_report_descriptor(bytes).unwrap())
    }
    const DESCRIPTOR: &[u8] = &[
        0x06, 0x00, 0xff, 0x09, 0x01, 0xa1, 0x01, 0x09, 0x02, 0x75, 0x08, 0x95, 0x40, 0x15, 0x00,
        0x26, 0xff, 0x00, 0x81, 0x00, 0x09, 0x03, 0x75, 0x08, 0x95, 0x40, 0x15, 0x00, 0x26, 0xff,
        0x00, 0x91, 0x00, 0xc0,
    ];
    #[test]
    fn accepts_vendor_interface_and_rejects_keyboard_led_interface() {
        validate(DESCRIPTOR).unwrap();
        assert!(validate(&[0x05, 0x08, 0x75, 0x01, 0x95, 0x05, 0x91, 0x02]).is_err());
    }
    #[test]
    fn static_color_uses_unnumbered_report_and_rgb_order() {
        let report = static_report([0x12, 0x34, 0x56]);
        assert_eq!(
            &report[..13],
            &[0, 0x51, 0x2c, 0, 0, 0, 100, 0, 0, 2, 0x12, 0x34, 0x56]
        );
        assert!(report[13..].iter().all(|byte| *byte == 0));
    }

    fn lighting(mode: Mode, colors: &[Rgb]) -> Lighting<'_> {
        Lighting {
            mode,
            colors,
            random: false,
            speed: None,
            direction: None,
            brightness: 100,
        }
    }

    const RED: Rgb = [255, 0, 0];
    const GREEN: Rgb = [0, 255, 0];
    const BLUE: Rgb = [0, 0, 255];
    const MODES: [Mode; 10] = [
        Mode::Static,
        Mode::Breathing,
        Mode::ColorCycle,
        Mode::Reactive,
        Mode::Rainbow,
        Mode::Ripple,
        Mode::StarryNight,
        Mode::Quicksand,
        Mode::Current,
        Mode::RainDrop,
    ];

    #[test]
    fn static_effect_is_the_static_report() {
        let color = [0x12, 0x34, 0x56];
        let reports = reports(&lighting(Mode::Static, &[color])).unwrap();
        assert_eq!(reports, [static_report(color)]);
    }

    /// The bytes the keyboard confirmed on 2027-01-02.
    #[test]
    fn effects_match_the_reports_confirmed_by_the_keyboard() {
        let one = |lighting: &Lighting| {
            let reports = reports(lighting).unwrap();
            assert_eq!(reports.len(), 1);
            reports[0][1..20].to_vec()
        };
        let pad = |bytes: &[u8]| {
            let mut padded = bytes.to_vec();
            padded.resize(19, 0);
            padded
        };
        for (mode, number) in [
            (Mode::Breathing, 1),
            (Mode::Reactive, 3),
            (Mode::StarryNight, 6),
            (Mode::Current, 8),
            (Mode::RainDrop, 9),
        ] {
            assert_eq!(
                one(&lighting(mode, &[RED])),
                pad(&[0x51, 0x2c, number, 0, 30, 100, 0, 0, 2, 255, 0, 0])
            );
        }
        assert_eq!(
            one(&lighting(Mode::Breathing, &[RED, BLUE])),
            pad(&[0x51, 0x2c, 1, 0, 30, 100, 16, 0, 2, 255, 0, 0, 0, 0, 255])
        );
        assert_eq!(
            one(&Lighting {
                random: true,
                ..lighting(Mode::StarryNight, &[RED])
            }),
            pad(&[0x51, 0x2c, 6, 0, 30, 100, 1, 0, 2, 255, 0, 0])
        );
        assert_eq!(
            one(&Lighting {
                brightness: 50,
                ..lighting(Mode::ColorCycle, &[RED])
            }),
            pad(&[0x51, 0x2c, 2, 0, 30, 50, 0, 0, 2])
        );
    }

    #[test]
    fn rainbow_takes_three_reports_with_evenly_spaced_colors() {
        let reports_of = |lighting: &Lighting| reports(lighting).unwrap();
        let usual = reports_of(&lighting(Mode::Rainbow, &[BLUE]));
        assert_eq!(usual.len(), 3);
        assert_eq!(
            usual[0][1..20],
            [
                0x51, 0x2c, 4, 2, 30, 100, 0, 4, 2, 7, 14, 255, 0, 0, 28, 255, 128, 0, 0
            ]
        );
        assert_eq!(
            usual[1][1..22],
            [
                0x51, 0x2c, 4, 1, 42, 255, 255, 0, 57, 0, 255, 0, 71, 0, 255, 255, 85, 0, 0, 255, 0
            ]
        );
        assert_eq!(usual[2][1..10], [0x51, 0x2c, 4, 0, 100, 255, 0, 255, 0]);

        // Chosen colors replace the usual ones; later reports stay empty.
        let chosen = reports_of(&Lighting {
            direction: Some(Direction::Up),
            brightness: 50,
            ..lighting(Mode::Rainbow, &[RED, BLUE])
        });
        assert_eq!(
            chosen[0][1..20],
            [
                0x51, 0x2c, 4, 2, 30, 100, 0, 6, 2, 2, 50, 255, 0, 0, 100, 0, 0, 255, 0
            ]
        );
        assert!(chosen[1..].iter().all(|report| report[5..] == [0; 60]));
        // The usual rainbow has colors of its own, so it is dimmed by the keyboard.
        let dim = reports_of(&Lighting {
            brightness: 50,
            ..lighting(Mode::Rainbow, &[RED])
        });
        assert_eq!(dim[0][6], 50);
    }

    #[test]
    fn quicksand_fills_six_layers() {
        let given = reports(&lighting(Mode::Quicksand, &[RED, GREEN, BLUE])).unwrap();
        assert_eq!(given.len(), 2);
        assert_eq!(
            given[0][1..20],
            [
                0x51, 0x2c, 7, 1, 30, 100, 0, 2, 2, 255, 0, 0, 0, 255, 0, 0, 0, 255, 0
            ]
        );
        assert_eq!(
            given[1][1..15],
            [0x51, 0x2c, 7, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255, 0]
        );
        assert_eq!(
            quicksand(&[[240, 0, 60]]),
            [
                [240, 0, 60],
                [200, 0, 50],
                [160, 0, 40],
                [120, 0, 30],
                [80, 0, 20],
                [40, 0, 10]
            ]
        );
    }

    #[test]
    fn speed_is_a_delay_and_only_zero_brightness_is_dark() {
        let delay = |speed| {
            let lighting = Lighting {
                speed: Some(speed),
                ..lighting(Mode::Breathing, &[RED])
            };
            reports(&lighting).unwrap()[0][5]
        };
        assert_eq!((delay(0), delay(50), delay(100)), (255, 127, 0));
        assert_eq!(delay(DEFAULT_SPEED), 30);
        let level = |brightness| {
            let lighting = Lighting {
                brightness,
                ..lighting(Mode::ColorCycle, &[RED])
            };
            reports(&lighting).unwrap()[0][6]
        };
        assert_eq!(
            [0, 1, 25, 26, 99, 100].map(level),
            [0, 25, 25, 50, 100, 100]
        );
    }

    #[test]
    fn a_black_second_color_leaves_room_for_a_background() {
        let sky = reports(&lighting(Mode::StarryNight, &[RED, [0; 3], BLUE])).unwrap();
        assert_eq!(sky[0][7], COLORS_CHOSEN);
        assert_eq!(sky[0][10..19], [255, 0, 0, 0, 0, 0, 0, 0, 255]);
    }

    #[test]
    fn every_mode_accepts_what_it_declares_and_nothing_else() {
        for mode in MODES {
            let most = vec![RED; mode.max_colors()];
            for direction in Direction::ALL {
                let lighting = Lighting {
                    direction: Some(direction),
                    speed: Some(100),
                    ..lighting(mode, &most)
                };
                assert_eq!(
                    reports(&lighting).is_ok(),
                    mode.directions().contains(&direction),
                    "{mode:?} {direction}"
                );
            }
            let random = Lighting {
                random: true,
                ..lighting(mode, &most)
            };
            assert_eq!(reports(&random).is_ok(), mode.has_random(), "{mode:?}");
            let too_many = vec![RED; mode.max_colors() + 1];
            assert!(reports(&lighting(mode, &too_many)).is_err());
            assert!(reports(&lighting(mode, &[])).is_err());
            for (speed, brightness) in [(101, 100), (50, 101)] {
                let lighting = Lighting {
                    speed: Some(speed),
                    brightness,
                    ..lighting(mode, &most)
                };
                assert!(reports(&lighting).is_err());
            }
        }
    }

    /// A keyboard that accepts `accepted` bytes of each report and then sends `replies`.
    struct Keyboard {
        accepted: usize,
        replies: Vec<Vec<u8>>,
        writes: usize,
    }

    impl Write for Keyboard {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            self.writes += 1;
            Ok(self.accepted)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Read for Keyboard {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let reply = self.replies.pop().ok_or(io::ErrorKind::WouldBlock)?;
            buffer[..reply.len()].copy_from_slice(&reply);
            Ok(reply.len())
        }
    }

    #[test]
    fn a_report_counts_only_when_the_keyboard_confirms_it() {
        let report = static_report(RED);
        let mut other = report[1..].to_vec();
        other[10] = 1;
        // Replies are taken from the end: another one first, then the confirmation.
        let mut keyboard = Keyboard {
            accepted: 65,
            replies: vec![report[1..].to_vec(), other.clone()],
            writes: 0,
        };
        send(&mut keyboard, &report).unwrap();
        assert!(keyboard.replies.is_empty());

        keyboard.replies = vec![other];
        let error = send(&mut keyboard, &report).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(keyboard.writes, 2, "not sent again");
    }

    #[test]
    fn short_write_is_not_retried() {
        let mut keyboard = Keyboard {
            accepted: 64,
            replies: Vec::new(),
            writes: 0,
        };
        let error = send(&mut keyboard, &static_report([0; 3])).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WriteZero);
        assert_eq!(keyboard.writes, 1);
    }
}
