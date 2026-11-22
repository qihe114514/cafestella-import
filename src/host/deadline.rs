use std::cell::Cell;
use std::future::{Future, poll_fn};
use std::task::Poll;

pub fn error_status(status: &Cell<Option<u16>>) -> Option<u16> {
    status.get().filter(|status| !(200..300).contains(status))
}

// Poll the deadline first so it wins when both futures become ready together.
pub async fn until_deadline<T>(
    operation: impl Future<Output = T>,
    timer: impl Future<Output = ()>,
) -> Option<T> {
    let mut operation = std::pin::pin!(operation);
    let mut timer = std::pin::pin!(timer);
    poll_fn(|cx| {
        if timer.as_mut().poll(cx).is_ready() {
            return Poll::Ready(None);
        }
        operation.as_mut().poll(cx).map(Some)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::pin::Pin;
    use std::rc::Rc;
    use std::task::{Context, Waker};

    struct Probe {
        polls: Rc<Cell<usize>>,
        drops: Rc<Cell<usize>>,
        ready_after: usize,
    }

    impl Future for Probe {
        type Output = ();

        fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
            let count = self.polls.get() + 1;
            self.polls.set(count);
            if count >= self.ready_after {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        }
    }

    impl Drop for Probe {
        fn drop(&mut self) {
            self.drops.set(self.drops.get() + 1);
        }
    }

    fn probe(ready_after: usize) -> (Probe, Rc<Cell<usize>>, Rc<Cell<usize>>) {
        let polls = Rc::new(Cell::new(0));
        let drops = Rc::new(Cell::new(0));
        (
            Probe {
                polls: polls.clone(),
                drops: drops.clone(),
                ready_after,
            },
            polls,
            drops,
        )
    }

    #[test]
    fn deadline_cancels_operation_even_with_repeated_progress() {
        let (operation, polls, operation_drops) = probe(usize::MAX);
        let (timer, _, timer_drops) = probe(4);
        let mut future = Box::pin(until_deadline(operation, timer));
        let mut cx = Context::from_waker(Waker::noop());
        for _ in 0..3 {
            assert!(future.as_mut().poll(&mut cx).is_pending());
        }
        assert_eq!(future.as_mut().poll(&mut cx), Poll::Ready(None));
        drop(future);
        assert_eq!(polls.get(), 3);
        assert_eq!(operation_drops.get(), 1);
        assert_eq!(timer_drops.get(), 1);
    }

    #[test]
    fn completion_cancels_timer_and_preserves_result() {
        let (timer, _, timer_drops) = probe(usize::MAX);
        let mut future = Box::pin(until_deadline(async { 42 }, timer));
        let mut cx = Context::from_waker(Waker::noop());
        assert_eq!(future.as_mut().poll(&mut cx), Poll::Ready(Some(42)));
        drop(future);
        assert_eq!(timer_drops.get(), 1);
    }

    #[test]
    fn unauthorized_headers_survive_slow_body_timeout() {
        let status = Cell::new(None);
        let (timer, _, _) = probe(3);
        let operation = async {
            status.set(Some(401));
            std::future::pending::<()>().await;
        };
        let mut future = Box::pin(until_deadline(operation, timer));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(future.as_mut().poll(&mut cx).is_pending());
        assert_eq!(status.get(), Some(401));
        assert!(future.as_mut().poll(&mut cx).is_pending());
        assert_eq!(future.as_mut().poll(&mut cx), Poll::Ready(None));
        drop(future);
        assert_eq!(error_status(&status), Some(401));
    }

    #[test]
    fn timeout_without_error_headers_remains_transport_error() {
        let status = Cell::new(None);
        assert_eq!(error_status(&status), None);
        status.set(Some(200));
        assert_eq!(error_status(&status), None);
        status.set(Some(409));
        assert_eq!(error_status(&status), Some(409));
    }

    #[test]
    fn simultaneous_deadline_takes_precedence() {
        let (timer, _, _) = probe(1);
        let mut future = Box::pin(until_deadline(async { 42 }, timer));
        let mut cx = Context::from_waker(Waker::noop());
        assert_eq!(future.as_mut().poll(&mut cx), Poll::Ready(None));
    }
}
