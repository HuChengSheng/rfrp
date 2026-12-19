//! The frp work stream adapter shares its bucket with native relay code.
pub(crate) use rfrp_proxy::bandwidth::Limited;
pub use rfrp_proxy::bandwidth::Limiter;

#[cfg(test)]
mod tests {
    use super::*;
    use futures::io::AsyncWrite;
    use futures::{
        future::poll_fn,
        io::{AsyncReadExt, AsyncWriteExt, Cursor},
        poll,
    };
    use std::{pin::Pin, task::Poll, time::Duration};
    use tokio::time::advance;
    use tokio::time::Instant;

    #[tokio::test(start_paused = true)]
    async fn shares_one_burst_across_read_write_and_connections() {
        let limiter = Limiter::new(1000).unwrap();
        let mut first = Limited::new(Cursor::new(Vec::new()), &limiter);
        let mut second = Limited::new(Cursor::new(vec![42; 500]), &limiter);
        let start = Instant::now();
        first.write_all(&[1; 800]).await.unwrap();
        let mut data = [0u8; 500];
        second.read_exact(&mut data).await.unwrap();
        assert_eq!(data, [42; 500]);
        assert_eq!(start.elapsed(), Duration::from_millis(300));
        first.write_all(&[2; 1000]).await.unwrap();
        assert_eq!(start.elapsed(), Duration::from_millis(1300));
    }

    #[tokio::test(start_paused = true)]
    async fn partial_writes_return_unused_credit() {
        let limiter = Limiter::new(10).unwrap();
        let mut storage = [0u8; 3];
        let mut fixed = Limited::new(Cursor::new(&mut storage[..]), &limiter);
        let start = Instant::now();
        assert_eq!(fixed.write(b"0123456789").await.unwrap(), 3);
        let mut other = Limited::new(Cursor::new(Vec::new()), &limiter);
        other.write_all(b"3456789").await.unwrap();
        assert_eq!(start.elapsed(), Duration::ZERO);
        other.write_all(b"0").await.unwrap();
        assert_eq!(start.elapsed(), Duration::from_millis(100));
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_removes_waiter_and_does_not_delay_sibling() {
        let limiter = Limiter::new(100).unwrap();
        let mut idle = Limited::new(Cursor::new(Vec::new()), &limiter);
        let mut short = Limited::new(Cursor::new(Vec::new()), &limiter);
        idle.write_all(&[1; 100]).await.unwrap();
        assert!(poll!(idle.write_all(&[2; 100])).is_pending());
        assert!(poll!(short.write_all(&[3; 10])).is_pending());
        advance(Duration::from_millis(100)).await;
        drop(idle);
        assert!(poll!(short.write_all(&[3; 10])).is_ready());
    }

    #[tokio::test(start_paused = true)]
    async fn read_wait_preserves_data_when_caller_changes_buffer() {
        let limiter = Limiter::new(8).unwrap();
        let mut io = Limited::new(Cursor::new(b"abcdefgh".to_vec()), &limiter);
        let mut consume = Limited::new(Cursor::new(Vec::new()), &limiter);
        consume.write_all(b"12345678").await.unwrap();
        assert!(poll!(io.read(&mut [0; 8])).is_pending());
        let mut small = [0; 2];
        io.read_exact(&mut small).await.unwrap();
        assert_eq!(&small, b"ab");
        let mut rest = [0; 6];
        assert_eq!(
            poll!(io.read(&mut rest)).map(Result::unwrap),
            Poll::Ready(6)
        );
        assert_eq!(&rest, b"cdefgh");
    }

    #[tokio::test(start_paused = true)]
    async fn an_unpolled_but_live_waiter_cannot_stop_the_queue() {
        let limiter = Limiter::new(10).unwrap();
        let mut idle = Limited::new(Cursor::new(Vec::new()), &limiter);
        let mut active = Limited::new(Cursor::new(Vec::new()), &limiter);
        idle.write_all(b"0123456789").await.unwrap();
        assert!(poll!(idle.write_all(b"xxxxx")).is_pending());
        let start = Instant::now();
        active.write_all(b"y").await.unwrap();
        assert_eq!(start.elapsed(), Duration::from_millis(600));
        drop(idle); // Its five granted bytes are unused.
        assert!(poll!(poll_fn(|cx| Pin::new(&mut active).poll_write(cx, b"zzzzz"))).is_ready());
        assert!(Limiter::new(0).is_none());
    }
}
