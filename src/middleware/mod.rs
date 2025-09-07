use std::{future::Ready, ops::Deref, rc::Rc};

use ::actix_session::Session;
use ::actix_web_lab::middleware::Next;
use ::aw::{
    body::{BoxBody, MessageBody},
    dev::{ServiceRequest, ServiceResponse},
    http,
    web::Data,
    FromRequest, HttpMessage, HttpRequest, HttpResponse,
};
use ::sea_orm::EntityTrait;

use crate::state::Registry;
use entity::user::Model as UserModel;
use entity::{prelude::User, user::UserBlocked};

use jsonwebtoken::{decode, DecodingKey, Validation};
use crate::data::Claims;

#[derive(Debug, thiserror::Error)]
pub enum MiddlewareError {
    #[error("Authentication failure")]
    AuthenticationError,
}

impl ::aw::error::ResponseError for MiddlewareError {
    fn status_code(&self) -> http::StatusCode {
        match self {
            MiddlewareError::AuthenticationError => http::StatusCode::UNAUTHORIZED,
        }
    }

    fn error_response(&self) -> HttpResponse<BoxBody> {
        HttpResponse::build(self.status_code()).body(self.to_string())
    }
}

#[derive(Debug, Clone)]
pub struct Authenticated(pub Rc<UserModel>);

impl FromRequest for Authenticated {
    type Error = MiddlewareError;
    type Future = Ready<Result<Self, Self::Error>>;

    fn from_request(req: &HttpRequest, _payload: &mut ::aw::dev::Payload) -> Self::Future {
        std::future::ready({
            req.extensions()
                .get::<Self>()
                .cloned()
                .ok_or(MiddlewareError::AuthenticationError)
        })
    }
}

impl Deref for Authenticated {
    type Target = UserModel;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(Debug, Clone)]
pub struct MaybeAuthenticated(pub Option<UserModel>);

impl FromRequest for MaybeAuthenticated {
    type Error = MiddlewareError;
    type Future = Ready<Result<Self, Self::Error>>;

    fn from_request(req: &HttpRequest, _payload: &mut ::aw::dev::Payload) -> Self::Future {
        std::future::ready(Ok(Self(req.extensions().get::<UserModel>().cloned())))
    }
}

impl Deref for MaybeAuthenticated {
    type Target = Option<UserModel>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

pub async fn auth(
    session: Session,
    reg: Data<Registry>,
    req: ServiceRequest,
    next: Next<impl MessageBody>,
) -> Result<ServiceResponse<impl MessageBody>, ::aw::Error> {
    if reg.jwt_secret.is_some() && (req.uri().path() == "/game-on-line/default.asp" || req.uri().path() == "/game-on-line/games") {
        if let Some(claims) = extract_claims(&reg, &req) {
            if claims.exp < (chrono::Utc::now().timestamp() as u64) {
                return Err(MiddlewareError::AuthenticationError.into())
            }

            let user_id: Result<u32, _> = claims.sub.parse();
            let Some(user_id) = user_id.ok() else {
                return Err(MiddlewareError::AuthenticationError.into())
            };

            let Ok(Some(user)) = User::find_by_id(user_id).one(&reg.db).await else {
                return Err(MiddlewareError::AuthenticationError.into())
            };

            if user.is_blocked != UserBlocked::Nope {
                return Err(MiddlewareError::AuthenticationError.into())
            }

            println!("JWT auth for user id={}", user.id);
            req.extensions_mut().insert(Authenticated(Rc::new(user.clone())));
            req.extensions_mut().insert(MaybeAuthenticated(Some(user)));
        }
    } else if reg.steam_key.is_some() {
        if let Ok(Some(user_id)) = session.get::<u32>("user_id") {
            if let Ok(Some(user)) = User::find_by_id(user_id).one(&reg.db).await {
                if user.is_blocked == UserBlocked::Nope {
                    req.extensions_mut()
                        .insert(Authenticated(Rc::new(user.clone())));
                    req.extensions_mut().insert(MaybeAuthenticated(Some(user)));
                }
            }
        }
    }

    // pre-processing
    next.call(req).await
    // post-processing
}

fn extract_claims(reg: &Data<Registry>, req: &ServiceRequest,) -> Option<Claims> {
    let secret = reg.jwt_secret?.as_ref();

    let Some(auth_header) = req.headers().get("Authorization") else {
        return None;
    };

    let Some(auth_value) = auth_header.to_str().ok() else {
        return None;
    };

    if !auth_value.starts_with("Bearer ") {
        return None;
    }

    let Some(token) = auth_value.split(' ').nth(1) else {
        return None;
    };

    match decode::<Claims>(token, &DecodingKey::from_secret(secret), &Validation::default()) {
        Ok(token_data) => return Some(token_data.claims),
        Err(_) => None,
    }
}
