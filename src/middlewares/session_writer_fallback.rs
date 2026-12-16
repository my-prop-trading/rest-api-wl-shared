use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use service_sdk::{
    my_logger::{LogEventCtx, LOGGER},
    my_no_sql_sdk::{
        abstractions::DataSynchronizationPeriod,
        data_writer::{MyNoSqlDataWriter, MyNoSqlWriterSettings},
    },
};

use super::{SessionEntity, SESSION_PARTITION_KEY_VALUE};

/// How long a read from the MyNoSql server may take. The server can be in another region from
/// the service, so the read is bounded: a session which is not found in time is not found.
const READ_TIMEOUT: Duration = Duration::from_secs(2);

/// Reads a session straight from the MyNoSql server, for a token which is not in the reader yet.
///
/// The reader of a service gets a new row a moment after the server has it, and a service in
/// another region gets it later still. A token which RefreshToken has just issued is on the
/// server, but it can be missing from the reader for about a second. Without this fallback it
/// is refused with 401 during that time (PROP25-3123).
///
/// MyNoSqlWriter must name the server and namespace which hold `sessionsentites`. The writer of
/// the SDK logs the url of a request which the server refuses with 400 (a table it does not
/// have, for one), and that url carries the token.
pub struct SessionWriterFallback {
    settings: Arc<dyn MyNoSqlWriterSettings + Send + Sync + 'static>,
    writer: MyNoSqlDataWriter<SessionEntity>,
    not_configured_is_logged: AtomicBool,
}

impl SessionWriterFallback {
    pub fn new(settings: Arc<dyn MyNoSqlWriterSettings + Send + Sync + 'static>) -> Self {
        // Only reads go through this writer: it never creates the table, and the sync period
        // is not used.
        let mut writer =
            MyNoSqlDataWriter::new(settings.clone(), None, DataSynchronizationPeriod::Sec5);
        // MyNoSqlServer speaks HTTP/1.1 only, and SDK 0.5 defaults the writer to h2.
        writer.use_h1();

        Self {
            settings,
            writer,
            not_configured_is_logged: AtomicBool::new(false),
        }
    }

    /// The session of the token as the server has it. None when the server has no such
    /// session, when the read fails or takes too long, or when MyNoSqlWriter is empty. This
    /// code never logs the token: it grants access.
    pub async fn get_session(&self, session_token: &str) -> Option<SessionEntity> {
        // An empty row key does not name a row: the server could answer it with the whole
        // partition, which the writer can not read as one session.
        if session_token.trim().is_empty() {
            return None;
        }

        // The setting is read at every use, so it can be filled in without a restart. An
        // empty one means the fallback is not configured: the token is refused as before.
        if self.settings.get_url().await.trim().is_empty() {
            if !self.not_configured_is_logged.swap(true, Ordering::Relaxed) {
                LOGGER.write_warning(
                    "SessionWriterFallback",
                    "MyNoSqlWriter is not configured: tokens missing from the reader are not looked up on the server",
                    LogEventCtx::new(),
                );
            }
            return None;
        }

        let read = self
            .writer
            .get_entity(SESSION_PARTITION_KEY_VALUE, session_token, None);

        // Every read of the server is logged with its duration, so the logs tell how often the
        // fallback runs, how often it finds the session and what a read costs.
        let started = Instant::now();
        let result = tokio::time::timeout(READ_TIMEOUT, read).await;
        let elapsed_ms = started.elapsed().as_millis().to_string();

        match result {
            Ok(Ok(Some(session))) => {
                LOGGER.write_info(
                    "SessionWriterFallback",
                    "Session is not in the reader yet, found on the server",
                    LogEventCtx::new()
                        .add("client_id", &session.trader_id)
                        .add("elapsed_ms", elapsed_ms),
                );
                Some(session)
            }
            Ok(Ok(None)) => {
                LOGGER.write_info(
                    "SessionWriterFallback",
                    "Session is not on the server either",
                    LogEventCtx::new().add("elapsed_ms", elapsed_ms),
                );
                None
            }
            Ok(Err(err)) => {
                LOGGER.write_warning(
                    "SessionWriterFallback",
                    format!("Failed to read the session from the server: {:?}", err),
                    LogEventCtx::new().add("elapsed_ms", elapsed_ms),
                );
                None
            }
            Err(_) => {
                LOGGER.write_warning(
                    "SessionWriterFallback",
                    format!(
                        "Reading the session from the server took longer than {:?}",
                        READ_TIMEOUT
                    ),
                    LogEventCtx::new(),
                );
                None
            }
        }
    }
}
