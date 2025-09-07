use super::*;

use crate::data::Claims;
use crate::manager::{GameManager, GameManagerError};
use crate::middleware::Authenticated;

use jsonwebtoken::{encode, EncodingKey, Header};
use sea_orm::{Order, QueryOrder};

pub fn config(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::resource("default.asp")
            .route(web::get().to(get))
            .route(web::post().to(post)),
    );

    cfg.service(
        web::resource("token")
            .route(web::post().to(token))
            .route(web::get().to(HttpResponse::NotImplemented)),
    );

    cfg.service(
        web::resource("games")
            .route(web::get().to(games))
            .route(web::post().to(HttpResponse::NotImplemented)),
    );
}

impl ResponseError for GameManagerError {
    fn status_code(&self) -> StatusCode {
        match self {
            GameManagerError::GameNotFound(_) => StatusCode::NOT_FOUND,
            GameManagerError::IncorrectPlayerId(_) => StatusCode::NOT_ACCEPTABLE,
            GameManagerError::DbErr(_) => StatusCode::SERVICE_UNAVAILABLE,
            GameManagerError::GameNotActive(_) => StatusCode::NOT_ACCEPTABLE,
            GameManagerError::IncorrectStepNumber => StatusCode::NOT_ACCEPTABLE,
            GameManagerError::IncorrectIncomeSteps => StatusCode::NOT_ACCEPTABLE,
            GameManagerError::IncorrectIncomePlayers => StatusCode::NOT_ACCEPTABLE,
        }
    }

    fn error_response(&self) -> HttpResponse<BoxBody> {
        let mut res = HttpResponse::new(self.status_code());
        let h_value = header::HeaderValue::from_static("text/html; charset=utf-8");
        res.headers_mut().insert(header::CONTENT_TYPE, h_value);
        res.set_body(BoxBody::new(format!("Error occurred: {:?}", self)))
    }
}

#[derive(Debug, ::thiserror::Error)]
enum ActionTokenError {
    #[error("Steam web ticket is invalid")]
    InvalidWebTicket,
    #[error("Steam user not registered")]
    UnregisteredSteamUser,
    #[error("JWT Auth was disabled on this server")]
    JwtAuthDisabled,
    #[error("Active game not found")]
    ActiveGameNotFound,
    #[error("Db Connection error: {0}")]
    DbErr(DbErr),
}

impl ResponseError for ActionTokenError {
    fn status_code(&self) -> StatusCode {
        match self {
            ActionTokenError::InvalidWebTicket => StatusCode::NOT_ACCEPTABLE,
            ActionTokenError::UnregisteredSteamUser => StatusCode::NOT_ACCEPTABLE,
            ActionTokenError::JwtAuthDisabled => StatusCode::NOT_IMPLEMENTED,
            ActionTokenError::ActiveGameNotFound => StatusCode::NOT_ACCEPTABLE,
            ActionTokenError::DbErr(_) => StatusCode::SERVICE_UNAVAILABLE,
        }
    }

    fn error_response(&self) -> HttpResponse<BoxBody> {
        ::log::error!("{:?}", &self);
        let res = HttpResponse::new(self.status_code());
        let body = BoxBody::new(format!(
            "error occured (HTTP ERROR #{})",
            self.status_code()
        ));
        res.set_body(body).map_into_boxed_body()
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct ParamGameInfo {
    #[serde(alias = "USERID")]
    player_id: u32,
    #[serde(alias = "ID")]
    game_id: u32,
    // #[serde(alias = "API_KEY")]
    // api_key: String,
}

async fn get(
    req: HttpRequest,
    reg: Data<Registry>,
    Query(ParamGameInfo { player_id, game_id }): Query<ParamGameInfo>
) -> ::aw::Result<impl Responder, GameManagerError> {
    let mut gm: GameManager;

    if reg.jwt_secret.is_some() {
        let user = match req.extensions().get::<Authenticated>().cloned() {
            Some(Authenticated(user)) => Some(user),
            _ => None,
        }.ok_or(GameManagerError::IncorrectPlayerId(0))?;

        let turns: Vec<u32> = turn::Entity::find()
            .filter(turn::Column::GameId.eq(game_id))
            .filter(turn::Column::UserId.eq(user.id))
            .filter(turn::Column::StepNumber.eq(1))
            .select_only()
            .column(entity::turn::Column::PlayerNumber)
            .into_tuple()
            .all(&reg.db)
            .await
            .map_err(GameManagerError::DbErr)?;
        
        let player_number = turns.first()
            .ok_or(GameManagerError::IncorrectPlayerId(user.id))?;

        gm = GameManager::load_game(&reg.db, game_id).await?;
        gm.set_pid(*player_number)?;
    } else {
        gm = GameManager::load_game(&reg.db, game_id).await?;
        gm.set_pid(player_id)?;
    }

    let packet = gm.get_info(PacketType::OG_CONTROL_PACKET);

    Ok(KdlabNetObject(packet))
}

async fn post(
    req: HttpRequest,
    reg: Data<Registry>,
    packet: ::aw::Result<Packet>
) -> ::aw::Result<impl Responder> {
    let mut p = packet?;

    if reg.jwt_secret.is_some() {
        let user = match req.extensions().get::<Authenticated>().cloned() {
            Some(Authenticated(user)) => Some(user),
            _ => None,
        }.ok_or(GameManagerError::IncorrectPlayerId(0))?;

        let turns: Vec<u32> = turn::Entity::find()
            .filter(turn::Column::GameId.eq(p.gmid))
            .filter(turn::Column::UserId.eq(user.id))
            .filter(turn::Column::StepNumber.eq(1))
            .select_only()
            .column(entity::turn::Column::PlayerNumber)
            .into_tuple()
            .all(&reg.db)
            .await
            .map_err(GameManagerError::DbErr)?;
        
        if turns.first() != Some(&p.packet_owner_pid) {
            return Err(GameManagerError::IncorrectPlayerId(user.id).into());
        }
    }

    let mut gm = GameManager::load_game(&reg.db, p.gmid).await?;
    gm.set_pid(p.packet_owner_pid)?;

    match p.t_type {
        PacketType::OG_CONTROL_PACKET => {
            gm.apply_results(&mut p).await?;
        }
        PacketType::OG_SEEDS_PACKET => {
            return match gm.apply_step(&mut p).await {
                Ok(_) => Ok(Either::Left("OK:KDLAB")),
                Err(GameManagerError::IncorrectIncomeSteps) => {
                    Ok(Either::Left("NEXT_MOVE")) // it's wrong
                }
                Err(e) => Err(e)?,
            };
        }
        PacketType::OG_REFRESH_PACKET => {
            let packet = gm.get_refresh_packet(&p).await?;
            return Ok(Either::Right(KdlabNetObject(packet)));
        }
        t => {
            warn!("unimplemented OG packet: {:?}", t);
            warn!("packet IN: {:#?}", &p);
        }
    }

    Ok(Either::Left("OK:KDLAB"))
}

async fn token(reg: Data<Registry>, body: web::Bytes) -> ::aw::Result<impl Responder> {
    let jwt_secret = reg.jwt_secret.ok_or(ActionTokenError::JwtAuthDisabled)?;
    let steam_key = reg.steam_key.ok_or(ActionTokenError::JwtAuthDisabled)?;
    let app_id = reg.app_id.ok_or(ActionTokenError::JwtAuthDisabled)?;

    let steam_id = check_steam_web_ticket(steam_key, app_id, &body)
        .await
        .ok_or(ActionTokenError::InvalidWebTicket)?;

    let user = user::Entity::find()
        .filter(user::Column::SteamId.eq(steam_id as i64))
        .one(&reg.db)
        .await
        .map_err(ActionTokenError::DbErr)?
        .ok_or(ActionTokenError::UnregisteredSteamUser)?;

    let my_claims = Claims {
        sub: user.id.to_string(),
        // expired in 12 hours
        exp: (chrono::Utc::now().timestamp() + 12 * 3600) as u64,
    };

    let token = encode(
        &Header::default(), 
        &my_claims, 
        &EncodingKey::from_secret(jwt_secret.as_ref())
    ).unwrap();

    Ok(token)
}

async fn games(
    reg: Data<Registry>,
    Authenticated(user): Authenticated
) -> ::aw::Result<impl Responder> {
    let turns: Vec<u32> = turn::Entity::find()
        .filter(turn::Column::UserId.eq(user.id))
        .select_only()
        .column(entity::turn::Column::GameId)
        .distinct()
        .into_tuple()
        .all(&reg.db)
        .await
        .map_err(GameManagerError::DbErr)?;

    let strings: Vec<String> = turns.iter().map(|turn| turn.to_string()).collect();
    Ok(strings.join(","))
}

#[derive(Debug, Deserialize)]
struct AuthenticateUserTicketParams {
    pub result: String,
    #[serde(rename = "steamid")]
    pub steam_id: String,
    #[serde(rename = "vacbanned")]
    pub vac_banned: bool,
    #[serde(rename = "publisherbanned")]
    pub publisher_banned: bool,
}

#[derive(Debug, Deserialize)]
struct AuthenticateUserTicketResponse {
    pub params: AuthenticateUserTicketParams,
}

#[derive(Debug, Deserialize)]
struct WebResponse {
    pub response: AuthenticateUserTicketResponse,
}

async fn check_steam_web_ticket(web_api_key: &str, app_id: &str, ticket: &[u8]) -> Option<u64> {
    let ticket_hex = hex::encode(ticket);

    let params = [
        ("key", web_api_key),
        ("appid", app_id),
        ("ticket", &ticket_hex),
    ];

    let response = reqwest::Client::new()
        .get("https://api.steampowered.com/ISteamUserAuth/AuthenticateUserTicket/v1/")
        .query(&params)
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }

    let api_response: WebResponse = response.json::<WebResponse>().await.ok()?;
    let params = &api_response.response.params;
    if params.result != "OK" || params.vac_banned || params.publisher_banned {
        return None;
    }

    params.steam_id.parse::<u64>().ok()
}
