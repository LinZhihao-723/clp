//! [`SpiderJobSubmitter`] implementation for [`SpiderClient`].

use std::time::Duration;

use async_trait::async_trait;
use spider_client::SpiderClient;
use spider_client::error::ClientError;
use spider_core::job::JobState;
use spider_core::task::TaskGraph;
use spider_core::types::id::JobId;
use spider_core::types::id::ResourceGroupId;
use spider_core::types::io::TaskGraphInput;

use super::JobOutcome;
use super::SpiderJobSubmitter;
use crate::Error;

#[async_trait]
impl SpiderJobSubmitter for SpiderClient {
    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`SpiderClient::submit_job`]'s errors.
    async fn submit_job(
        &self,
        resource_group_id: ResourceGroupId,
        graph: &TaskGraph,
        input: &TaskGraphInput,
    ) -> Result<JobId, Error> {
        Ok(Self::submit_job(self, resource_group_id, graph, input).await?)
    }

    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`SpiderClient::get_job_state`]'s errors.
    /// * [`SpiderClient::start_job`]'s errors, as [`Error::SpiderClient`], except
    ///   [`ClientError::InvalidJobState`], after which the method still polls for a terminal state.
    async fn run_job_to_completion(
        &self,
        spider_job_id: JobId,
        poll_interval: Duration,
    ) -> Result<JobOutcome, Error> {
        match self.start_job(spider_job_id).await {
            Ok(_) | Err(ClientError::InvalidJobState(_)) => {}
            Err(error) => return Err(error.into()),
        }

        let terminal_state = loop {
            let state = repeat_failed_read(|| self.get_job_state(spider_job_id)).await?;
            if state.is_terminal() {
                break state;
            }
            tokio::time::sleep(poll_interval).await;
        };

        Ok(match terminal_state {
            JobState::Succeeded => JobOutcome::Succeeded,
            JobState::Failed => {
                let error_message = match self.get_job_error(spider_job_id).await {
                    Ok(error_message) => error_message,
                    Err(error) => {
                        tracing::warn!(
                            spider_job_id = % spider_job_id,
                            error = % error,
                            "Failed to fetch the Spider job error.",
                        );
                        format!("<failed to fetch job error: {error}>")
                    }
                };
                JobOutcome::Failed { error_message }
            }
            JobState::Cancelled => JobOutcome::Cancelled,
            _ => unreachable!("a terminal Spider state must have a terminal outcome"),
        })
    }

    /// # Errors
    ///
    /// ## Forwarded from calls
    ///
    /// * [`SpiderClient::cancel_job`]'s errors, as [`Error::SpiderClient`], except
    ///   [`ClientError::InvalidJobState`], which indicates the job is already being cancelled or
    ///   has already terminated.
    async fn cancel_job(&self, spider_job_id: JobId) -> Result<(), Error> {
        match Self::cancel_job(self, spider_job_id).await {
            Ok(_) | Err(ClientError::InvalidJobState(_)) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

/// Calls `read`, which must not change anything, until it returns something else than
/// [`ClientError::Server`], or too often. That is also the error of a connection that breaks in
/// the middle of a response, which the client doesn't repeat.
///
/// # Type Parameters
///
/// * `OutputType` - The type of the output of `read`.
/// * `FutureType` - The type of the future of `read`.
///
/// # Returns
///
/// The output of `read` on success.
///
/// # Errors
///
/// ## Forwarded from calls
///
/// * `read`'s errors.
pub async fn repeat_failed_read<
    OutputType,
    FutureType: Future<Output = Result<OutputType, ClientError>>,
>(
    read: impl Fn() -> FutureType,
) -> Result<OutputType, ClientError> {
    const DELAY: Duration = Duration::from_millis(200);
    const MAX_NUM_REPETITIONS: usize = 10;

    let mut num_repetitions = 0;
    loop {
        match read().await {
            Err(ClientError::Server(error)) if MAX_NUM_REPETITIONS > num_repetitions => {
                tracing::warn!(error = % error, "Failed to read from Spider. Trying again.");
                num_repetitions += 1;
                tokio::time::sleep(DELAY).await;
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use spider_client::error::ClientError;

    use super::repeat_failed_read;

    #[tokio::test(start_paused = true)]
    async fn only_server_errors_are_repeated_and_not_forever() {
        for (num_failures, error, expected_num_calls, is_ok) in [
            (0, ClientError::JobNotFound, 1, true),
            (3, ClientError::Server(String::new()), 4, true),
            (100, ClientError::Server(String::new()), 11, false),
            (1, ClientError::JobNotFound, 1, false),
        ] {
            let error = &error;
            let num_calls = &AtomicUsize::new(0);
            let result = repeat_failed_read(|| async move {
                if num_failures <= num_calls.fetch_add(1, Ordering::Relaxed) {
                    return Ok(());
                }
                Err(match error {
                    ClientError::Server(message) => ClientError::Server(message.clone()),
                    _ => ClientError::JobNotFound,
                })
            })
            .await;
            assert_eq!(result.is_ok(), is_ok);
            assert_eq!(num_calls.load(Ordering::Relaxed), expected_num_calls);
        }
    }
}
