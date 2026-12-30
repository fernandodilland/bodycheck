//! Random bodies with hints right or wrong, against what a plain reading of the rules expects.

use std::pin::Pin;
use std::task::{Context, Poll};

use bodycheck::{Kind, check};
use bytes::Bytes;
use http::HeaderMap;
use http_body::{Body, Frame, SizeHint};
use proptest::prelude::*;

#[derive(Clone, Copy, Debug)]
enum Op {
    Data(u8),
    Trailers,
    Pause,
}

/// What `size_hint()` says at a step, against the bytes really left.
#[derive(Clone, Copy, Debug)]
enum Hint {
    Right,
    Exact(i8),
    AtLeast(i8),
    AtMost(i8),
    Unknown,
}

fn shift(left: u64, by: i8) -> u64 {
    left.saturating_add_signed(i64::from(by))
}

impl Hint {
    fn bounds(self, left: u64) -> (u64, Option<u64>) {
        match self {
            Self::Right => (left, Some(left)),
            Self::Exact(by) => (shift(left, by), Some(shift(left, by))),
            Self::AtLeast(by) => (shift(left, by), None),
            Self::AtMost(by) => (0, Some(shift(left, by))),
            Self::Unknown => (0, None),
        }
    }
}

/// A body that gives `ops`, with the hints of the table at each position.
#[derive(Clone, Debug)]
struct Table {
    ops: Vec<Op>,
    at: usize,
    hints: Vec<Hint>,
    /// `None` is the right answer.
    ends: Vec<Option<bool>>,
}

impl Table {
    fn left(&self, at: usize) -> u64 {
        self.ops[at..]
            .iter()
            .map(|op| {
                if let Op::Data(n) = op {
                    u64::from(*n)
                } else {
                    0
                }
            })
            .sum()
    }

    fn right_end(&self, at: usize) -> bool {
        self.ops[at..].iter().all(|op| matches!(op, Op::Pause))
    }

    fn end_at(&self, at: usize) -> bool {
        self.ends[at].unwrap_or_else(|| self.right_end(at))
    }

    fn bounds(&self, at: usize) -> (u64, Option<u64>) {
        self.hints[at].bounds(self.left(at))
    }

    /// The errors and advice that the rules call for, read straight from the table.
    fn expected(&self) -> (Vec<Kind>, Vec<Kind>) {
        let n = self.ops.len();
        let ready = |from: usize| (from..n).find(|&j| !matches!(self.ops[j], Op::Pause));
        let mut errors = Vec::new();
        if (0..=n).any(|at| {
            let (lower, upper) = self.bounds(at);
            let left = self.left(at);
            lower > left || upper.is_some_and(|u| u < left)
        }) {
            errors.push(Kind::SizeHint);
        }
        if (0..n).any(|at| self.end_at(at) && ready(at).is_some()) {
            errors.push(Kind::EndStream);
        }
        let trailers = self.ops.iter().position(|op| matches!(op, Op::Trailers));
        if trailers.is_some_and(|t| ready(t + 1).is_some()) {
            errors.push(Kind::AfterTrailers);
        }
        let mut advice = Vec::new();
        let last = (0..n).rev().find(|&j| !matches!(self.ops[j], Op::Pause));
        let late = match last {
            None => !self.end_at(0),
            Some(d) => trailers.is_none() && !self.end_at(d + 1),
        };
        if late {
            advice.push(Kind::LateEnd);
        }
        if self.ops.iter().any(|op| matches!(op, Op::Data(0))) {
            advice.push(Kind::EmptyFrame);
        }
        (errors, advice)
    }
}

impl Body for Table {
    type Data = Bytes;
    type Error = String;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, String>>> {
        let Some(&op) = self.ops.get(self.at) else {
            return Poll::Ready(None);
        };
        self.at += 1;
        match op {
            Op::Data(n) => Poll::Ready(Some(Ok(Frame::data(Bytes::from(vec![b'x'; n.into()]))))),
            Op::Trailers => Poll::Ready(Some(Ok(Frame::trailers(HeaderMap::new())))),
            Op::Pause => {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.end_at(self.at)
    }

    fn size_hint(&self) -> SizeHint {
        let (lower, upper) = self.bounds(self.at);
        let mut hint = SizeHint::new();
        hint.set_lower(lower);
        if let Some(upper) = upper {
            hint.set_upper(upper);
        }
        hint
    }
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![5 => (0_u8..5).prop_map(Op::Data), 1 => Just(Op::Trailers), 1 => Just(Op::Pause)]
}

fn hint() -> impl Strategy<Value = Hint> {
    prop_oneof![
        8 => Just(Hint::Right),
        1 => (-2_i8..=2).prop_map(Hint::Exact),
        1 => (-2_i8..=2).prop_map(Hint::AtLeast),
        1 => (-2_i8..=2).prop_map(Hint::AtMost),
        1 => Just(Hint::Unknown),
    ]
}

fn table() -> impl Strategy<Value = Table> {
    prop::collection::vec(op(), 0..8).prop_flat_map(|ops| {
        let n = ops.len();
        (
            Just(ops),
            prop::collection::vec(hint(), n + 1),
            prop::collection::vec(
                prop_oneof![6 => Just(None), 1 => any::<bool>().prop_map(Some)],
                n + 1,
            ),
        )
            .prop_map(|(ops, hints, ends)| Table {
                ops,
                at: 0,
                hints,
                ends,
            })
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    #[test]
    fn the_report_is_what_the_rules_call_for(table in table()) {
        let (errors, advice) = table.expected();
        let report = check(table.clone());
        let found: Vec<Kind> = report.errors().iter().map(bodycheck::Problem::kind).collect();
        let advised: Vec<Kind> = report.advice().iter().map(bodycheck::Problem::kind).collect();
        prop_assert_eq!(found, errors, "{}", report);
        prop_assert_eq!(advised, advice, "{}", report);
    }

    #[test]
    fn right_hints_give_no_errors(ops in prop::collection::vec(op(), 0..12)) {
        let n = ops.len();
        let trailers = ops.iter().position(|op| matches!(op, Op::Trailers));
        // Cut what comes after the first trailers.
        let ops = trailers.map_or(ops.clone(), |t| ops[..=t].to_vec());
        let table = Table { hints: vec![Hint::Right; n + 1], ends: vec![None; n + 1], ops, at: 0 };
        prop_assert!(check(table).is_ok());
    }
}
