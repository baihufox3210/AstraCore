//! What can be adjusted about an effect besides its color and brightness.
use super::color::hex;
use crate::util::invalid_input;
use astracore_types::{Direction, Rgb};
use serde::{Deserialize, Serialize};
use std::{fmt, io, str::FromStr};

/// Further colors of an effect, after the main one. Serialized as a list.
#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Vec<Rgb>", into = "Vec<Rgb>")]
pub struct Colors {
    count: u8,
    /// Black from `count` on, so that equal lists compare equal.
    colors: [Rgb; Self::MAX],
}

impl Colors {
    pub const MAX: usize = 6;
    pub const NONE: Self = Self {
        count: 0,
        colors: [[0; 3]; Self::MAX],
    };

    pub fn new(colors: &[Rgb]) -> io::Result<Self> {
        let mut list = Self::NONE;
        list.colors
            .get_mut(..colors.len())
            .ok_or_else(|| {
                invalid_input(format!("at most {} more colors are possible", Self::MAX))
            })?
            .copy_from_slice(colors);
        list.count = colors.len() as u8;
        Ok(list)
    }

    pub fn as_slice(&self) -> &[Rgb] {
        &self.colors[..usize::from(self.count)]
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The first `count` colors.
    fn truncated(mut self, count: u8) -> Self {
        if count < self.count {
            self.count = count;
            self.colors[usize::from(count)..].fill([0; 3]);
        }
        self
    }

    pub(super) fn map(mut self, convert: impl Fn(Rgb) -> Rgb) -> Self {
        for color in &mut self.colors[..usize::from(self.count)] {
            *color = convert(*color);
        }
        self
    }
}

impl fmt::Debug for Colors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.as_slice()).finish()
    }
}

impl TryFrom<Vec<Rgb>> for Colors {
    type Error = io::Error;
    fn try_from(colors: Vec<Rgb>) -> io::Result<Self> {
        Self::new(&colors)
    }
}

impl From<Colors> for Vec<Rgb> {
    fn from(colors: Colors) -> Self {
        colors.as_slice().to_vec()
    }
}

impl fmt::Display for Colors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let list: Vec<_> = self.as_slice().iter().copied().map(hex).collect();
        f.write_str(&list.join(","))
    }
}

/// `RRGGBB,RRGGBB,...`
impl FromStr for Colors {
    type Err = io::Error;
    fn from_str(value: &str) -> io::Result<Self> {
        let colors: Vec<Rgb> = value
            .split(',')
            .map(super::parse_hex)
            .collect::<io::Result<_>>()?;
        Self::new(&colors)
    }
}

/// How an effect runs. What is not set is left to the device.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EffectOptions {
    /// 0 (slowest) to 100 (fastest).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<Direction>,
    #[serde(default, skip_serializing_if = "Colors::is_empty")]
    pub colors: Colors,
    /// Let the device choose the colors.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub random: bool,
}

impl EffectOptions {
    pub const DEFAULT: Self = Self {
        speed: None,
        direction: None,
        colors: Colors::NONE,
        random: false,
    };

    pub fn is_default(&self) -> bool {
        *self == Self::DEFAULT
    }
}

/// The options that are set, each after a space: ` speed 50% direction up`.
impl fmt::Display for EffectOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.colors.is_empty() {
            write!(f, " colors +{}", self.colors)?;
        }
        if self.random {
            f.write_str(" random colors")?;
        }
        if let Some(speed) = self.speed {
            write!(f, " speed {speed}%")?;
        }
        if let Some(direction) = self.direction {
            write!(f, " direction {direction}")?;
        }
        Ok(())
    }
}

/// Which options an effect has on a device, for a front end to build its controls from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionSupport {
    /// The speed used when none is set; `None` if the speed cannot be changed.
    pub default_speed: Option<u8>,
    /// Empty if the direction cannot be changed; otherwise the first is used when none is set.
    pub directions: Vec<Direction>,
    /// How many colors the effect takes after the main one.
    pub extra_colors: u8,
    pub random: bool,
}

impl OptionSupport {
    /// Refuse options the effect does not have.
    pub(super) fn check(&self, options: &EffectOptions) -> Result<(), String> {
        if options.speed.is_some() && self.default_speed.is_none() {
            return Err("has no adjustable speed".to_owned());
        }
        if let Some(direction) = options.direction
            && !self.directions.contains(&direction)
        {
            return Err(if self.directions.is_empty() {
                "has no direction".to_owned()
            } else {
                format!("does not go {direction}")
            });
        }
        if options.colors.as_slice().len() > usize::from(self.extra_colors) {
            return Err(match self.extra_colors {
                0 => "takes no further colors".to_owned(),
                1 => "takes only one more color".to_owned(),
                most => format!("takes at most {most} more colors"),
            });
        }
        if options.random && !self.random {
            return Err("has no random colors".to_owned());
        }
        Ok(())
    }

    /// Leave out what the effect does not have.
    pub(super) fn fit(&self, options: EffectOptions) -> EffectOptions {
        EffectOptions {
            speed: options.speed.filter(|_| self.default_speed.is_some()),
            direction: options
                .direction
                .filter(|direction| self.directions.contains(direction)),
            colors: options.colors.truncated(self.extra_colors),
            random: options.random && self.random,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: Rgb = [255, 0, 0];
    const BLUE: Rgb = [0, 0, 255];

    fn options() -> EffectOptions {
        EffectOptions {
            speed: Some(40),
            direction: Some(Direction::Up),
            colors: Colors::new(&[RED, BLUE]).unwrap(),
            random: true,
        }
    }

    #[test]
    fn only_set_options_are_written() {
        assert_eq!(
            serde_json::to_string(&EffectOptions::default()).unwrap(),
            "{}"
        );
        assert!(EffectOptions::default().is_default());
        let json = serde_json::to_string(&options()).unwrap();
        assert_eq!(
            json,
            r#"{"speed":40,"direction":"up","colors":[[255,0,0],[0,0,255]],"random":true}"#
        );
        assert_eq!(
            serde_json::from_str::<EffectOptions>(&json).unwrap(),
            options()
        );
        assert_eq!(
            serde_json::from_str::<EffectOptions>("{}").unwrap(),
            EffectOptions::DEFAULT
        );
        for bad in [
            r#"{"speeed":1}"#,
            r#"{"direction":"sideways"}"#,
            r#"{"colors":[[0,0,0],[0,0,0],[0,0,0],[0,0,0],[0,0,0],[0,0,0],[0,0,0]]}"#,
        ] {
            assert!(serde_json::from_str::<EffectOptions>(bad).is_err(), "{bad}");
        }
        assert_eq!(
            options().to_string(),
            " colors +FF0000,0000FF random colors speed 40% direction up"
        );
    }

    #[test]
    fn colors_are_read_as_a_list() {
        let colors: Colors = "FF0000,0000ff".parse().unwrap();
        assert_eq!(colors.as_slice(), [RED, BLUE]);
        for bad in ["", "FF0000,", "red", "1,2"] {
            assert!(bad.parse::<Colors>().is_err(), "{bad}");
        }
        assert!(["000000"; 7].join(",").parse::<Colors>().is_err());
        assert_eq!(colors.truncated(1), Colors::new(&[RED]).unwrap());
        assert_eq!(colors.truncated(5), colors);
        // Calibration reaches every color, and nothing after the last one.
        let dimmed = colors.map(|rgb| rgb.map(|channel| channel / 5));
        assert_eq!(dimmed, Colors::new(&[[51, 0, 0], [0, 0, 51]]).unwrap());
        assert!(Colors::NONE.map(|_| RED).is_empty());
        assert_eq!(Colors::NONE.map(|_| RED), Colors::NONE);
    }

    #[test]
    fn unsupported_options_are_refused_or_left_out() {
        let none = OptionSupport::default();
        let all = OptionSupport {
            default_speed: Some(50),
            directions: vec![Direction::Up],
            extra_colors: 2,
            random: true,
        };
        assert!(none.check(&EffectOptions::DEFAULT).is_ok());
        assert!(none.fit(options()).is_default());
        assert!(all.check(&options()).is_ok());
        assert_eq!(all.fit(options()), options());
        let one_each: [(EffectOptions, &str); 4] = [
            (
                EffectOptions {
                    speed: Some(1),
                    ..EffectOptions::DEFAULT
                },
                "has no adjustable speed",
            ),
            (
                EffectOptions {
                    direction: Some(Direction::Up),
                    ..EffectOptions::DEFAULT
                },
                "has no direction",
            ),
            (
                EffectOptions {
                    colors: Colors::new(&[RED]).unwrap(),
                    ..EffectOptions::DEFAULT
                },
                "takes no further colors",
            ),
            (
                EffectOptions {
                    random: true,
                    ..EffectOptions::DEFAULT
                },
                "has no random colors",
            ),
        ];
        for (options, reason) in one_each {
            assert_eq!(none.check(&options).unwrap_err(), reason);
            assert!(all.check(&options).is_ok());
        }
        let down = EffectOptions {
            direction: Some(Direction::Down),
            ..EffectOptions::DEFAULT
        };
        assert_eq!(all.check(&down).unwrap_err(), "does not go down");
    }
}
