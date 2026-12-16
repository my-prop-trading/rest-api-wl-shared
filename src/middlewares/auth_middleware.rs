service_sdk::macros::use_my_http_server!();
use std::sync::Arc;

use my_http_server::{HttpContext, HttpFailResult, HttpOkResult, HttpServerMiddleware};
use service_sdk::my_no_sql_sdk::reader::MyNoSqlDataReaderTcp;

use crate::KV_BRAND_ID;

use super::{
    GetSessionApiKey, GetSessionToken, OpenApiKeyEntity, SessionEntity,
    TradingPlatformRequestCredentials,
};

pub struct AuthSessionMiddleware {
    sessions_reader: Arc<MyNoSqlDataReaderTcp<SessionEntity>>,
    #[cfg(feature = "auth-middleware-writer-fallback")]
    writer_fallback: Option<super::SessionWriterFallback>,
}

pub struct AuthApiKeyMiddleware {
    api_key_reader: Arc<MyNoSqlDataReaderTcp<OpenApiKeyEntity>>,
}

impl AuthSessionMiddleware {
    pub fn new(sessions_reader: Arc<MyNoSqlDataReaderTcp<SessionEntity>>) -> Self {
        Self {
            sessions_reader,
            #[cfg(feature = "auth-middleware-writer-fallback")]
            writer_fallback: None,
        }
    }

    /// A token which is not in the reader is looked up on the MyNoSql server as well.
    #[cfg(feature = "auth-middleware-writer-fallback")]
    pub fn with_writer_fallback(
        sessions_reader: Arc<MyNoSqlDataReaderTcp<SessionEntity>>,
        writer_fallback: super::SessionWriterFallback,
    ) -> Self {
        Self {
            sessions_reader,
            writer_fallback: Some(writer_fallback),
        }
    }

    async fn find_session(&self, session_token: &str) -> Option<Arc<SessionEntity>> {
        let session = self
            .sessions_reader
            .get_entity(&SessionEntity::get_pk(), session_token);

        if session.is_some() {
            return session;
        }

        #[cfg(feature = "auth-middleware-writer-fallback")]
        if let Some(writer_fallback) = &self.writer_fallback {
            return writer_fallback
                .get_session(session_token)
                .await
                .map(Arc::new);
        }

        None
    }
}

impl AuthApiKeyMiddleware {
    pub fn new(api_key_reader: Arc<MyNoSqlDataReaderTcp<OpenApiKeyEntity>>) -> Self {
        Self { api_key_reader }
    }
}

#[async_trait::async_trait]
impl HttpServerMiddleware for AuthSessionMiddleware {
    async fn handle_request(
        &self,
        ctx: &mut HttpContext,
    ) -> Option<Result<HttpOkResult, HttpFailResult>> {
        let session_token = ctx.get_session_token();

        if session_token.is_none() {
            return None;
        }

        let session_id = session_token.unwrap();

        let token_entity = self.find_session(session_id).await;

        if token_entity.is_none() {
            return None;
        }

        let token_entity = token_entity.unwrap();

        let brand_id = token_entity.brand_id.clone();
        ctx.request
            .set_key_value(KV_BRAND_ID.to_string(), brand_id.into_bytes());

        ctx.credentials = Some(Box::new(TradingPlatformRequestCredentials::new(
            token_entity,
        )));

        None
    }
}

#[async_trait::async_trait]
impl HttpServerMiddleware for AuthApiKeyMiddleware {
    async fn handle_request(
        &self,
        ctx: &mut HttpContext,
    ) -> Option<Result<HttpOkResult, HttpFailResult>> {
        let session_token = ctx.get_session_api_key();

        if session_token.is_none() {
            return None;
        }

        let session_id = session_token.unwrap();

        let token_entity = self
            .api_key_reader
            .get_entity(&OpenApiKeyEntity::get_pk(), session_id);

        if token_entity.is_none() {
            return None;
        }

        let token_entity = token_entity.unwrap();

        let brand_id = token_entity.brand_id.clone();
        ctx.request
            .set_key_value(KV_BRAND_ID.to_string(), brand_id.into_bytes());

        ctx.credentials = Some(Box::new(TradingPlatformRequestCredentials::new(
            token_entity,
        )));

        None
    }
}
