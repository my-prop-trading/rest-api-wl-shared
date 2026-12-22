use std::sync::Arc;

use service_sdk::{
    my_http_server::controllers::{ControllersAuthorization, RequiredClaims},
    my_no_sql_sdk::reader::MyNoSqlDataReaderTcp,
    HttpServerBuilder,
};

use crate::middlewares::{
    AuthFailResponseFactory, AuthSessionMiddleware, JwtSettingsProvider, JwtVerifier,
    SessionEntity,
};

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

/// PROP25-3131: as [`configure_rest_api_server`], and JWT access tokens are verified as well.
/// The provider is asked on every request, so new keys apply without a restart.
pub fn configure_rest_api_server_with_jwt(
    http_server_builder: &mut HttpServerBuilder,
    sessions_reader: Arc<MyNoSqlDataReaderTcp<SessionEntity>>,
    jwt_settings: Arc<dyn JwtSettingsProvider>,
) {
    http_server_builder.set_authorization(ControllersAuthorization::BearerAuthentication {
        global: true,
        global_claims: RequiredClaims::no_claims(),
    });

    http_server_builder.set_auth_error_factory(AuthFailResponseFactory);

    let verifier = Arc::new(JwtVerifier::new(jwt_settings));
    verifier.start_background();

    http_server_builder.add_auth_middleware(Arc::new(
        AuthSessionMiddleware::new(sessions_reader).with_jwt(verifier),
    ));
}
