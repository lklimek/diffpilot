//! Thread-scoped tracing for tests on synchronous or current-thread Tokio runtimes.

use std::io::{self, Write};
use std::sync::{Arc, Mutex, PoisonError};

use tracing_subscriber::layer::SubscriberExt;

#[derive(Debug, Default)]
struct Buffer(Mutex<Vec<u8>>);

impl Write for &Buffer {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Lines logged on the current thread since [`LogCapture::start`].
#[derive(Debug)]
pub(crate) struct LogCapture {
    buffer: Arc<Buffer>,
    _subscriber: tracing::subscriber::DefaultGuard,
}

impl LogCapture {
    /// Routes events from this thread to a private buffer until the capture is dropped.
    pub(crate) fn start() -> Self {
        let buffer = Arc::new(Buffer::default());
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(Arc::clone(&buffer))
            .finish()
            .with(crate::memcan::payload_log_cap());
        Self {
            buffer,
            _subscriber: tracing::subscriber::set_default(subscriber),
        }
    }

    /// Everything captured so far.
    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.buffer.0.lock().unwrap_or_else(PoisonError::into_inner))
            .into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_even_when_the_caller_has_its_own_subscriber() {
        let _outer = tracing::subscriber::set_default(tracing::subscriber::NoSubscriber::default());
        let capture = LogCapture::start();
        tracing::debug!("captured inside another subscriber");
        assert!(
            capture
                .text()
                .contains("captured inside another subscriber")
        );
    }

    #[test]
    fn each_thread_captures_only_its_own_lines() {
        let capture = LogCapture::start();
        let other = std::thread::spawn(|| {
            let capture = LogCapture::start();
            tracing::info!("line-of-the-other-thread");
            capture.text()
        })
        .join()
        .expect("thread");
        tracing::info!("line-of-this-thread");
        let own = capture.text();
        assert!(own.contains("line-of-this-thread"), "{own}");
        assert!(!own.contains("line-of-the-other-thread"), "{own}");
        assert!(other.contains("line-of-the-other-thread"), "{other}");
        assert!(!other.contains("line-of-this-thread"), "{other}");
    }
}
