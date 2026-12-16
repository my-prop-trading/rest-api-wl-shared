use std::sync::Arc;

use service_sdk::{
    my_http_server::controllers::{ControllersAuthorization, RequiredClaims},
    my_no_sql_sdk::reader::MyNoSqlDataReaderTcp,
    HttpServerBuilder,
};

use crate::middlewares::{AuthFailResponseFactory, AuthSessionMiddleware, SessionEntity};

pub fn configure_rest_api_server(
    http_server_builder: &mut HttpServerBuilder,
    sessions_reader: Arc<MyNoSqlDataReaderTcp<SessionEntity>>,
) {
    http_server_builder.set_authorization(ControllersAuthorization::BearerAuthentication {
        global: true,
        global_claims: RequiredClaims::no_claims(),
    });

    http_server_builder.set_auth_error_factory(AuthFailResponseFactory);

    http_server_builder.add_auth_middleware(Arc::new(AuthSessionMiddleware::new(sessions_reader)));
}

/// Same as [`configure_rest_api_server`], and a token which is not in the reader yet is looked
/// up on the MyNoSql server (PROP25-3123). For a service whose reader lags behind the server,
/// such as one in another region: a token fresh from RefreshToken is accepted at once.
#[cfg(feature = "auth-middleware-writer-fallback")]
pub fn configure_rest_api_server_with_writer_fallback(
    http_server_builder: &mut HttpServerBuilder,
    sessions_reader: Arc<MyNoSqlDataReaderTcp<SessionEntity>>,
    writer_settings: Arc<
        dyn service_sdk::my_no_sql_sdk::data_writer::MyNoSqlWriterSettings + Send + Sync + 'static,
    >,
) {
    http_server_builder.set_authorization(ControllersAuthorization::BearerAuthentication {
        global: true,
        global_claims: RequiredClaims::no_claims(),
    });

    http_server_builder.set_auth_error_factory(AuthFailResponseFactory);

    http_server_builder.add_auth_middleware(Arc::new(AuthSessionMiddleware::with_writer_fallback(
        sessions_reader,
        crate::middlewares::SessionWriterFallback::new(writer_settings),
    )));
}
