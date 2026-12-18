//! Bound disk work independently of Tokio's large default blocking pool.
use std::sync::{Arc, OnceLock};
static DISK: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
pub async fn run<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    let permit = DISK
        .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(8)))
        .clone()
        .acquire_owned()
        .await
        .map_err(|e| e.to_string())?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .map_err(|e| e.to_string())
}
#[cfg(test)]
mod tests {
    #[tokio::test(flavor = "current_thread")]
    async fn blocking_reads_do_not_stall_runtime_progress() {
        let slow = super::run(|| std::thread::sleep(std::time::Duration::from_millis(50)));
        let pulse = async {
            tokio::time::timeout(
                std::time::Duration::from_millis(20),
                tokio::time::sleep(std::time::Duration::from_millis(1)),
            )
            .await
            .is_ok()
        };
        let (_, progressed) = tokio::join!(slow, pulse);
        assert!(progressed);
    }
}
