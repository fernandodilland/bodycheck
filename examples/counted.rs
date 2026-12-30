//! Checks a wrapper that counts the bytes of a body, first as it is often written and then
//! with the hints passed on.
//!
//! ```sh
//! cargo run --example counted
//! ```

use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Buf;
use http_body::{Body, Frame, SizeHint};

struct Counted<B> {
    inner: B,
    bytes: usize,
    pass_hints: bool,
}

impl<B: Body + Unpin> Body for Counted<B> {
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<B::Data>, B::Error>>> {
        let polled = Pin::new(&mut self.inner).poll_frame(cx);
        if let Poll::Ready(Some(Ok(frame))) = &polled
            && let Some(data) = frame.data_ref()
        {
            self.bytes += data.remaining();
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.pass_hints && self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        if self.pass_hints {
            self.inner.size_hint()
        } else {
            SizeHint::new()
        }
    }
}

fn main() {
    let forgets = bodycheck::wrapper(|inner| Counted {
        inner,
        bytes: 0,
        pass_hints: false,
    });
    println!("Without the hints:\n{forgets}");
    let passes = bodycheck::wrapper(|inner| Counted {
        inner,
        bytes: 0,
        pass_hints: true,
    });
    println!("With them: {passes}");
}
