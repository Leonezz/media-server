//! Two reference frames in decoding order (H.262 §7.6.2). Only a
//! completed I/P frame can enter history. The first field of an unfinished
//! frame is addressable by its complementary P field only.
use std::sync::Arc;

use super::{
    grid::{Image, Parity, Scan},
    motion::{Direction, Source},
};
use crate::{
    VideoError, VideoResult,
    h262::{access::Picture, codes::PictureType},
};

#[derive(Clone, Default)]
pub(super) enum History {
    #[default]
    Empty,
    Decoded {
        latest: Arc<Image>,
        older: Option<Arc<Image>>,
    },
}

impl History {
    fn latest(&self) -> Option<&Arc<Image>> {
        match self {
            Self::Empty => None,
            Self::Decoded { latest, .. } => Some(latest),
        }
    }

    pub fn advance(&mut self, kind: PictureType, image: &Arc<Image>) {
        if matches!(kind, PictureType::Intra | PictureType::Predictive) {
            *self = Self::Decoded {
                latest: image.clone(),
                older: self.latest().cloned(),
            };
        }
    }

    pub fn select(&self, picture: &Picture<'_>, first: Option<&Picture<'_>>) -> References<'_> {
        match picture.header.picture_coding_type {
            PictureType::Predictive => {
                if let Some(first) = first
                    && let Scan::Field(parity) = first.scan
                {
                    // §7.6.3.5 forbids using the previous frame from the P
                    // field of an I/P pair, including via skips and dual prime.
                    if first.header.picture_coding_type == PictureType::Intra {
                        return References::FirstOnly(parity);
                    }
                    return References::Second {
                        parity,
                        previous: self.latest().map(AsRef::as_ref),
                    };
                }
                References::Previous(self.latest().map(AsRef::as_ref))
            }
            PictureType::Bidirectional => match self {
                History::Empty => References::None,
                History::Decoded { latest, older } => References::Pair {
                    past: older.as_deref(),
                    future: latest,
                },
            },
            PictureType::Intra | PictureType::Reserved(_) => References::None,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum References<'a> {
    None,
    Previous(Option<&'a Image>),
    FirstOnly(Parity),
    Second {
        parity: Parity,
        previous: Option<&'a Image>,
    },
    Pair {
        past: Option<&'a Image>,
        future: &'a Image,
    },
}

impl References<'_> {
    pub fn resolve<'a>(&'a self, current: &'a Image, source: Source) -> VideoResult<&'a Image> {
        let first = |parity: Parity| matches!(source.scan,Scan::Field(p) if p==parity);
        let direction = source.direction;
        let result = match (*self, direction) {
            (Self::Previous(past), Direction::Forward) => past,
            (Self::FirstOnly(allowed), Direction::Forward) => match source.scan {
                Scan::Field(requested) if requested == allowed => Some(current),
                Scan::Field(requested) => {
                    return Err(crate::error::invalid(
                        "I/P field prediction",
                        requested as u8,
                    ));
                }
                Scan::Frame => {
                    return Err(crate::error::invalid(
                        "I/P picture_structure",
                        u8::from(crate::h262::codes::PictureStructure::Frame),
                    ));
                }
            },
            (Self::Second { parity, previous }, Direction::Forward) => {
                if first(parity) {
                    Some(current)
                } else {
                    previous
                }
            }
            (Self::Pair { past, .. }, Direction::Forward) => past,
            (Self::Pair { future, .. }, Direction::Backward) => Some(future),
            _ => None,
        };
        result.ok_or(VideoError::MissingReference { direction })
    }
}
