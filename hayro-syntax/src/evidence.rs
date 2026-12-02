//! Observations from an evidence-enabled PDF read.

use crate::object::ObjectIdentifier;
use crate::sync::{Arc, Mutex, MutexExt};
use alloc::collections::BTreeSet;
use alloc::vec::Vec;

/// A recovery or omission encountered while reading an object.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ReadEvidence {
    /// The containing indirect object, when known.
    pub object: Option<ObjectIdentifier>,
    /// The observed recovery or omission.
    pub kind: ReadIssue,
}

/// A change to the interpretation of the source bytes.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ReadIssue {
    /// The cross-reference map was rebuilt.
    RebuiltXref,
    /// A listed object could not be read.
    MissingObject,
    /// The terminator was found by scanning from the stream opener.
    StreamLength {
        /// The length specified in the dictionary.
        declared: Option<i64>,
        /// The byte distance from the stream opener's EOL to the terminator.
        recovered: usize,
        /// The bytes exposed to the decoder after trimming separator whitespace.
        payload: usize,
    },
    /// The JPEG decoder verified and removed whole restart intervals beyond the frame.
    VerifiedJpegTail(usize),
    /// The Flate stream ended incorrectly after producing the required samples.
    FlateTrailer,
    /// The JPEG dimensions disagree with the PDF dictionary.
    JpegDimensions {
        /// The dimensions in the PDF.
        declared: (u32, u32),
        /// The dimensions encoded in the JPEG.
        coded: (u32, u32),
    },
    /// The encoded samples failed verification.
    InvalidSamples,
    /// The caller could not provide the required working memory.
    MemoryBudget,
    /// A page tree node disagrees with its enumerated leaf count.
    PageCount {
        /// The declared number of leaves.
        declared: Option<i64>,
        /// The number of enumerated occurrences.
        actual: usize,
    },
    /// Page tree traversal omitted or substituted a child.
    PageTree,
    /// A filter entry was skipped.
    UnknownFilter(usize),
    /// A filter parameter was replaced by the empty dictionary.
    InvalidParameters(usize),
    /// The filters and their parameter array cannot be paired.
    UnpairedParameters,
    /// A requested font could not be resolved.
    MissingFont,
    /// An explicitly specified character map could not be loaded.
    MissingCMap,
    /// A text string or character could not be mapped.
    LostText,
    /// A referenced external object could not be interpreted.
    MissingXObject,
    /// A page content stream could not be read.
    PageContent,
    /// A content instruction could not be parsed.
    Operation(usize),
}

/// Admission of the objects examined in one read attempt.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Admission {
    /// All examined data was intact.
    Intact,
    /// Every recovery has positive proof that the frame was preserved.
    HarmlesslyRecovered,
    /// Recovery may have changed the document.
    ConsentRequired,
    /// A required part could not be decoded or verified.
    Corrupt,
    /// Insufficient memory prevented verification.
    OOM,
}

/// Cumulative, deduplicated observations shared by all readers of one document.
#[derive(Clone, Debug)]
pub struct Evidence(Arc<Mutex<BTreeSet<ReadEvidence>>>, pub(crate) usize);

impl Default for Evidence {
    fn default() -> Self {
        Self::with_budget(usize::MAX)
    }
}

impl Evidence {
    pub(crate) fn with_budget(bytes: usize) -> Self {
        Self(Arc::default(), bytes)
    }

    /// Classifies the completed reads in this attempt.
    pub fn admission(&self) -> Admission {
        let events = self.0.get();
        events
            .iter()
            .map(|event| match event.kind {
                ReadIssue::MemoryBudget => Admission::OOM,
                ReadIssue::VerifiedJpegTail(_) => Admission::HarmlesslyRecovered,
                ReadIssue::StreamLength { .. }
                    if event.object.is_some()
                        && events
                            .range(
                                ReadEvidence {
                                    object: event.object,
                                    kind: ReadIssue::VerifiedJpegTail(1),
                                }..=ReadEvidence {
                                    object: event.object,
                                    kind: ReadIssue::VerifiedJpegTail(usize::MAX),
                                },
                            )
                            .next()
                            .is_some() =>
                {
                    Admission::HarmlesslyRecovered
                }
                ReadIssue::RebuiltXref
                | ReadIssue::MissingObject
                | ReadIssue::PageTree
                | ReadIssue::PageCount { .. }
                | ReadIssue::StreamLength { .. }
                | ReadIssue::InvalidParameters(_)
                | ReadIssue::FlateTrailer => Admission::ConsentRequired,
                _ => Admission::Corrupt,
            })
            .max()
            .unwrap_or(Admission::Intact)
    }

    /// Returns the observations made so far.
    pub fn snapshot(&self) -> Vec<ReadEvidence> {
        self.0.get().iter().copied().collect()
    }

    /// Records a read observation from a downstream interpreter.
    pub fn record(&self, object: Option<ObjectIdentifier>, kind: ReadIssue) {
        self.0.get().insert(ReadEvidence { object, kind });
    }
}
