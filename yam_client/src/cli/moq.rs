//! Translate command-line intent to exactly one MOQT-23 operation before
//! opening outputs, discovering certificates, or creating a QUIC connection.
use moq_client::{client::MoqClientConfig, engine::MoqFetchRange};
use moq_formats::{
    primitives::{FullTrackName, GroupId, Location, ObjectId, TrackNamespace},
    transport::params::{GroupOrder, LocationFilter},
};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::{Args, Error, MoqFetchModeChoice, ParseIntError, RedactedValue, ValueEnum};
use crate::errors::{ClientError, ClientResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum MoqGroupOrderChoice {
    Ascending,
    Descending,
}

impl From<MoqGroupOrderChoice> for GroupOrder {
    fn from(value: MoqGroupOrderChoice) -> Self {
        match value {
            MoqGroupOrderChoice::Ascending => Self::Ascending,
            MoqGroupOrderChoice::Descending => Self::Descending,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoqFillChoice {
    Off,
    Relative(u64),
    Absolute(Location),
}

#[derive(Debug, Error)]
enum MoqPositionError {
    #[error("expected GROUP:OBJECT")]
    Location,
    #[error("expected off, relative:N or absolute:GROUP:OBJECT")]
    Fill,
    #[error("invalid unsigned integer")]
    Number(#[from] ParseIntError),
}

fn parse_location(raw: &str) -> Result<Location, MoqPositionError> {
    let (group, object) = raw.split_once(':').ok_or(MoqPositionError::Location)?;
    Ok(Location {
        group: GroupId(group.parse()?),
        object: ObjectId(object.parse()?),
    })
}

fn parse_fill(raw: &str) -> Result<MoqFillChoice, MoqPositionError> {
    if raw == "off" {
        Ok(MoqFillChoice::Off)
    } else if let Some(groups) = raw.strip_prefix("relative:") {
        Ok(MoqFillChoice::Relative(groups.parse()?))
    } else if let Some(start) = raw.strip_prefix("absolute:") {
        Ok(MoqFillChoice::Absolute(parse_location(start)?))
    } else {
        Err(MoqPositionError::Fill)
    }
}

#[derive(Clone, Default, Args)]
pub struct MoqPullArgs {
    /// Fetch a track and exit. With no bounds, read the latest group through the reported largest object. Omit to subscribe live.
    #[arg(long, value_enum, conflicts_with = "moq_fill")]
    pub moq_fetch: Option<MoqFetchModeChoice>,
    /// Track for standalone FETCH (default video)
    #[arg(long, requires = "moq_fetch")]
    pub moq_track: Option<String>,
    /// First location (inclusive). Defaults to 0:0 when only --moq-end is set.
    #[arg(long, requires = "moq_fetch", value_name = "GROUP:OBJECT", value_parser = RedactedValue(parse_location))]
    pub moq_start: Option<Location>,
    /// Last location of the standalone FETCH (inclusive, default latest)
    #[arg(long, requires = "moq_fetch", value_name = "GROUP:OBJECT", value_parser = RedactedValue(parse_location))]
    pub moq_end: Option<Location>,
    /// Fill before live delivery (default relative:1, the current group)
    #[arg(long, value_name = "off|relative:N|absolute:GROUP:OBJECT", value_parser = RedactedValue(parse_fill))]
    pub moq_fill: Option<MoqFillChoice>,
    /// Group delivery order. Objects within a group always ascend.
    #[arg(long, value_enum)]
    pub moq_group_order: Option<MoqGroupOrderChoice>,
}

#[derive(Clone, PartialEq, Eq)]
pub enum MoqPullPlan {
    Live {
        fill: Option<LocationFilter>,
        order: Option<GroupOrder>,
    },
    Standalone {
        track: String,
        range: MoqFetchRange,
        order: GroupOrder,
    },
}

impl Default for MoqPullPlan {
    fn default() -> Self {
        let config = MoqClientConfig::default();
        Self::Live {
            fill: config.fill,
            order: config.group_order,
        }
    }
}

impl MoqPullArgs {
    pub(crate) fn resolve(&self, namespace: Option<&TrackNamespace>) -> ClientResult<MoqPullPlan> {
        let invalid = |reason: &str| ClientError::InvalidArgument(reason.into());
        let standalone_args =
            self.moq_track.is_some() || self.moq_start.is_some() || self.moq_end.is_some();
        let order = self.moq_group_order.map(GroupOrder::from);
        let Some(namespace) = namespace else {
            if standalone_args
                || self.moq_fetch.is_some()
                || self.moq_fill.is_some()
                || order.is_some()
            {
                return Err(invalid("MoQ delivery options require a MoQ source"));
            }
            return Ok(MoqPullPlan::default());
        };
        if self.moq_fetch.is_some() {
            if self.moq_fill.is_some() {
                return Err(invalid("--moq-fill requires a live subscription"));
            }
            let track = self
                .moq_track
                .as_deref()
                .unwrap_or(FullTrackName::VIDEO_TRACK_NAME);
            namespace.validate_track_name(track.as_bytes()).ctx(
                ClientError::MoqFetch,
                |error| {
                    frame!("client.moq_fetch.validate_track", track_bytes = track.len())
                        .with_reason(error.diagnostic())
                },
            )?;
            let range = match (self.moq_start, self.moq_end) {
                (None, None) => MoqFetchRange::LatestGroup,
                (Some(start), None) => {
                    MoqFetchRange::Absolute(LocationFilter::AbsoluteStart { start })
                }
                (start, Some(end)) => {
                    let start = start.unwrap_or(Location::ZERO);
                    if start > end {
                        return Err(invalid("--moq-start must precede or equal --moq-end"));
                    }
                    MoqFetchRange::Absolute(LocationFilter::AbsoluteRange { start, end })
                }
            };
            return Ok(MoqPullPlan::Standalone {
                track: track.to_owned(),
                range,
                order: order.unwrap_or_default(),
            });
        }
        if standalone_args {
            return Err(invalid(
                "--moq-track, --moq-start and --moq-end require --moq-fetch standalone",
            ));
        }
        let fill = match self.moq_fill {
            None => MoqClientConfig::default().fill,
            Some(MoqFillChoice::Off) => None,
            Some(MoqFillChoice::Relative(groups)) => Some(LocationFilter::RelativeStart { groups }),
            Some(MoqFillChoice::Absolute(start)) => Some(LocationFilter::AbsoluteStart { start }),
        };
        Ok(MoqPullPlan::Live { fill, order })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{ClientCli, Command};
    use clap::Parser;

    fn parse(args: &[&str]) -> Result<MoqPullArgs, clap::Error> {
        let cli = ClientCli::try_parse_from(
            ["yam_client", "pull", "moqt://localhost/moq/live/test"]
                .into_iter()
                .chain(args.iter().copied()),
        )?;
        let Command::Pull(pull) = cli.command else {
            unreachable!()
        };
        Ok(pull.moq)
    }

    fn resolve(args: &[&str]) -> MoqPullPlan {
        let namespace = TrackNamespace::from_yams_stream("live", "test");
        parse(args).unwrap().resolve(Some(&namespace)).unwrap()
    }

    #[test]
    fn live_fill_is_distinct_from_a_finite_fetch() {
        assert!(matches!(
            resolve(&[]),
            MoqPullPlan::Live {
                fill: Some(LocationFilter::RelativeStart { groups: 1 }),
                order: None
            }
        ));
        assert!(matches!(
            resolve(&["--moq-fill", "off"]),
            MoqPullPlan::Live { fill: None, .. }
        ));
        assert!(matches!(
            resolve(&["--moq-fill", "relative:4"]),
            MoqPullPlan::Live {
                fill: Some(LocationFilter::RelativeStart { groups: 4 }),
                ..
            }
        ));
        assert!(matches!(
            resolve(&[
                "--moq-fill",
                "absolute:6:9",
                "--moq-group-order",
                "descending"
            ]),
            MoqPullPlan::Live {
                fill: Some(LocationFilter::AbsoluteStart {
                    start: Location {
                        group: GroupId(6),
                        object: ObjectId(9)
                    }
                }),
                order: Some(GroupOrder::Descending),
            }
        ));
        assert!(matches!(
            resolve(&["--moq-fetch", "standalone"]),
            MoqPullPlan::Standalone { track, range: MoqFetchRange::LatestGroup, order: GroupOrder::Ascending } if track == "video"
        ));
    }

    #[test]
    fn fetch_uses_the_full_vi64_domain_and_inclusive_bounds() {
        let max = "18446744073709551615:18446744073709551615";
        let result = resolve(&[
            "--moq-fetch",
            "standalone",
            "--moq-track",
            "audio",
            "--moq-start",
            max,
            "--moq-end",
            max,
            "--moq-group-order",
            "descending",
        ]);
        assert!(matches!(result, MoqPullPlan::Standalone {
            track, range: MoqFetchRange::Absolute(LocationFilter::AbsoluteRange {start, end}), order: GroupOrder::Descending
        } if track == "audio" && start == end && start.group.0 == u64::MAX && end.object.0 == u64::MAX));
        assert!(matches!(
            resolve(&["--moq-fetch", "standalone", "--moq-end", "1:2"]),
            MoqPullPlan::Standalone {
                range: MoqFetchRange::Absolute(LocationFilter::AbsoluteRange {
                    start: Location::ZERO,
                    ..
                }),
                ..
            }
        ));
        assert!(matches!(
            resolve(&["--moq-fetch", "standalone", "--moq-start", "1:2"]),
            MoqPullPlan::Standalone {
                range: MoqFetchRange::Absolute(LocationFilter::AbsoluteStart {
                    start: Location {
                        group: GroupId(1),
                        object: ObjectId(2)
                    }
                }),
                ..
            }
        ));
        assert!(matches!(
            resolve(&["--moq-fetch", "standalone", "--moq-start", "0:0"]),
            MoqPullPlan::Standalone {
                range: MoqFetchRange::Absolute(LocationFilter::AbsoluteStart {
                    start: Location::ZERO
                }),
                ..
            }
        ));
    }

    #[test]
    fn retired_joining_modes_and_ambiguous_or_private_arguments_are_rejected() {
        for args in [
            &["--moq-fetch", "relative"][..],
            &["--moq-fetch", "absolute"],
            &["--moq-track", "video"],
            &["--moq-start", "0:0"],
            &["--moq-fetch", "standalone", "--moq-fill", "off"],
            &["--moq-fill", "absolute:PRIVATE:3"],
            &["--moq-fill", "relative:18446744073709551616"],
            &["--moq-fill", "absolute:2:3:4"],
        ] {
            let Err(error) = parse(args) else {
                panic!("accepted invalid MoQ delivery options")
            };
            assert!(!error.to_string().contains("PRIVATE"));
        }
        let namespace = TrackNamespace::from_yams_stream("live", "test");
        let reversed = parse(&[
            "--moq-fetch",
            "standalone",
            "--moq-start",
            "2:3",
            "--moq-end",
            "2:2",
        ])
        .unwrap();
        assert!(reversed.resolve(Some(&namespace)).is_err());
        assert!(
            parse(&["--moq-fill", "off"])
                .unwrap()
                .resolve(None)
                .is_err()
        );
    }

    #[test]
    fn fetch_track_errors_keep_the_format_cause_and_hide_the_track_name() {
        let namespace = TrackNamespace::from_yams_stream("live", "test");
        let mut history = parse(&["--moq-fetch", "standalone"]).unwrap();
        let private = "PRIVATE_";
        let long = private.repeat(TrackNamespace::MAX_NAME_BYTES as usize / private.len());
        for (name, code) in [
            (String::new(), "moq.protocol_violation"),
            (long, "moq.field_length"),
        ] {
            let len = name.len();
            history.moq_track = Some(name);
            let Err(error) = history.resolve(Some(&namespace)) else {
                panic!("accepted invalid fetch track name");
            };
            assert!(matches!(error, ClientError::MoqFetch(_)));
            assert!(
                yams_diagnostics::find_source::<moq_formats::errors::MoqFormatError>(&error)
                    .is_some()
            );
            let message = error.public_message();
            assert!(message.contains(code), "{message}");
            assert!(
                message.contains("client.moq_fetch.validate_track"),
                "{message}"
            );
            assert!(message.contains(&format!("track_bytes={len}")), "{message}");
            assert!(message.contains("cli/moq.rs:"), "{message}");
            assert!(!message.contains(private));
        }
    }
}
