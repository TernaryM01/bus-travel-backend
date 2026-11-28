use axum::{extract::State, http::StatusCode, Extension};
use chrono::{DateTime, Utc};
use sea_orm::{ActiveEnum, ActiveModelTrait, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, Set};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::extract::{Json, Path};
use crate::entities::booking::{PaymentStatus, PickupStatus};
use crate::entities::journey::JourneyStatus;
use crate::entities::{booking, journey};
use crate::error::{AppError, AppResult};
use crate::handlers::shared::{self, Cities, JourneyDetail};
use crate::utils::jwt::Claims;
use crate::AppState;

#[derive(Debug, Serialize)]
pub struct DriverJourneyResponse {
    pub id: Uuid,
    pub origin_city: String,
    pub destination_city: String,
    pub departure_time: DateTime<Utc>,
    pub total_seats: i32,
    pub booked_seats: i32,
    pub status: JourneyStatus,
}

/// List journeys assigned to the logged-in driver
pub async fn my_journeys(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
) -> AppResult<Json<Vec<DriverJourneyResponse>>> {
    let journeys = journey::Entity::find()
        .filter(journey::Column::DriverId.eq(claims.sub))
        .order_by_desc(journey::Column::DepartureTime)
        .order_by_asc(journey::Column::Id)
        .all(&state.db)
        .await?;

    let cities = Cities::load(&state.db).await?;
    let journey_ids: Vec<Uuid> = journeys.iter().map(|j| j.id).collect();
    let booked_seats = shared::booked_seats(&state.db, &journey_ids).await?;

    let responses = journeys
        .into_iter()
        .map(|j| {
            Ok(DriverJourneyResponse {
                id: j.id,
                origin_city: cities.name(j.origin_city_id)?,
                destination_city: cities.name(j.destination_city_id)?,
                departure_time: j.departure_time.with_timezone(&Utc),
                total_seats: j.total_seats,
                booked_seats: booked_seats.get(&j.id).copied().unwrap_or(0),
                status: j.status,
            })
        })
        .collect::<AppResult<_>>()?;

    Ok(Json(responses))
}

/// The destination city's drop-off station, where the driver ends the journey
#[derive(Debug, Serialize)]
pub struct Station {
    pub name: String,
    pub lat: f64,
    pub lng: f64,
}

#[derive(Debug, Serialize)]
pub struct PassengerUser {
    pub name: String,
}

/// A paid booking on the journey: someone to pick up
#[derive(Debug, Serialize)]
pub struct Passenger {
    pub id: Uuid,
    pub user: PassengerUser,
    pub seats: i32,
    pub pickup_lat: f64,
    pub pickup_lng: f64,
    pub pickup_status: PickupStatus,
}

#[derive(Debug, Serialize)]
pub struct DriverJourneyDetailResponse {
    #[serde(flatten)]
    pub journey: JourneyDetail,
    pub station: Station,
    pub passengers: Vec<Passenger>,
}

/// One journey assigned to the driver, with its passengers and drop-off station
pub async fn get_journey(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(journey_id): Path<Uuid>,
) -> AppResult<Json<DriverJourneyDetailResponse>> {
    // Verify the journey is assigned to this driver
    let journey = journey::Entity::find_by_id(journey_id)
        .one(&state.db)
        .await?
        .ok_or_else(|| AppError::NotFound("Perjalanan tidak ditemukan".to_string()))?;

    if journey.driver_id != Some(claims.sub) {
        return Err(AppError::Forbidden(
            "Anda tidak ditugaskan pada perjalanan ini".to_string(),
        ));
    }

    let cities = Cities::load(&state.db).await?;
    let destination = cities.get(journey.destination_city_id)?;
    let passengers = shared::journey_bookings(&state.db, journey.id, &[PaymentStatus::Paid])
        .await?
        .into_iter()
        .map(|(b, user)| Passenger {
            id: b.id,
            user: PassengerUser { name: user.name },
            seats: b.seats,
            pickup_lat: b.pickup_lat,
            pickup_lng: b.pickup_lng,
            pickup_status: b.pickup_status,
        })
        .collect();

    Ok(Json(DriverJourneyDetailResponse {
        journey: shared::journey_detail(&journey, &cities)?,
        station: Station {
            name: destination.station_name.clone(),
            lat: destination.station_lat,
            lng: destination.station_lng,
        },
        passengers,
    }))
}

// ============ Pickup Process ============

#[derive(Debug, Deserialize)]
pub struct UpdateJourneyStatusRequest {
    pub status: JourneyStatus,
}

#[derive(Debug, Deserialize)]
pub struct UpdatePickupStatusRequest {
    pub pickup_status: PickupStatus,
}

/// Position of a status in the journey's sequence of stages
fn stage_index(status: JourneyStatus) -> i32 {
    match status {
        JourneyStatus::Scheduled => 0,
        JourneyStatus::PickingUp => 1,
        JourneyStatus::InTransit => 2,
        JourneyStatus::Finished => 3,
    }
}

/// Move a journey one stage forwards or backwards
pub async fn update_journey_status(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(journey_id): Path<Uuid>,
    Json(payload): Json<UpdateJourneyStatusRequest>,
) -> AppResult<StatusCode> {
    // Verify the journey is assigned to this driver
    let journey = journey::Entity::find_by_id(journey_id)
        .one(&state.db)
        .await?
        .ok_or_else(|| AppError::NotFound("Perjalanan tidak ditemukan".to_string()))?;

    if journey.driver_id != Some(claims.sub) {
        return Err(AppError::Forbidden(
            "Anda tidak ditugaskan pada perjalanan ini".to_string(),
        ));
    }

    if (stage_index(payload.status) - stage_index(journey.status)).abs() != 1 {
        return Err(AppError::Conflict(
            "Status perjalanan hanya dapat diubah satu tahap maju atau mundur".to_string(),
        ));
    }

    // Every passenger must be either picked up or marked as no-show before leaving
    if payload.status == JourneyStatus::InTransit {
        let pending = booking::Entity::find()
            .filter(booking::Column::JourneyId.eq(journey.id))
            .filter(booking::Column::PickupStatus.eq(PickupStatus::Pending))
            .filter(booking::Column::PaymentStatus.eq(PaymentStatus::Paid))
            .count(&state.db)
            .await?;

        if pending > 0 {
            return Err(AppError::Conflict(format!(
                "Masih ada {} penumpang yang belum dijemput. Tandai sebagai sudah dijemput atau tidak hadir terlebih dahulu",
                pending
            )));
        }
    }

    // Starting pickup ends every payment still pending on this journey
    if payload.status == JourneyStatus::PickingUp && journey.status == JourneyStatus::Scheduled {
        booking::Entity::update_many()
            .filter(booking::Column::JourneyId.eq(journey.id))
            .filter(booking::Column::PaymentStatus.eq(PaymentStatus::Pending))
            .col_expr(booking::Column::PaymentStatus, PaymentStatus::Failed.as_enum())
            .exec(&state.db)
            .await?;
    }

    let mut active: journey::ActiveModel = journey.into();
    active.status = Set(payload.status);
    active.update(&state.db).await?;

    Ok(StatusCode::NO_CONTENT)
}

/// Set a passenger's pickup status while the journey is in the pickup stage
pub async fn update_pickup_status(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path((journey_id, booking_id)): Path<(Uuid, Uuid)>,
    Json(payload): Json<UpdatePickupStatusRequest>,
) -> AppResult<StatusCode> {
    // Verify the journey is assigned to this driver
    let journey = journey::Entity::find_by_id(journey_id)
        .one(&state.db)
        .await?
        .ok_or_else(|| AppError::NotFound("Perjalanan tidak ditemukan".to_string()))?;

    if journey.driver_id != Some(claims.sub) {
        return Err(AppError::Forbidden(
            "Anda tidak ditugaskan pada perjalanan ini".to_string(),
        ));
    }

    // The booking must belong to this journey (and be paid)
    let booking_record = booking::Entity::find_by_id(booking_id)
        .filter(booking::Column::JourneyId.eq(journey.id))
        .filter(booking::Column::PaymentStatus.eq(PaymentStatus::Paid))
        .one(&state.db)
        .await?
        .ok_or_else(|| AppError::NotFound("Pesanan tidak ditemukan".to_string()))?;

    if journey.status != JourneyStatus::PickingUp {
        return Err(AppError::Conflict(
            "Status penjemputan hanya dapat diubah saat perjalanan dalam tahap penjemputan".to_string(),
        ));
    }

    let mut active: booking::ActiveModel = booking_record.into();
    active.pickup_status = Set(payload.pickup_status);
    active.update(&state.db).await?;

    Ok(StatusCode::NO_CONTENT)
}
