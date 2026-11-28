use axum::{extract::State, http::StatusCode, Extension};
use chrono::{DateTime, Utc};
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, Set};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::extract::Json;
use crate::entities::booking::{PaymentStatus, PickupStatus};
use crate::entities::{booking, city, journey, user};
use crate::error::{AppError, AppResult};
use crate::handlers::shared::{self, check_new_booking, BookingResponse, Cities, NewBooking, PaymentPageResponse, PickupArea};
use crate::payment;
use crate::utils::jwt::Claims;
use crate::AppState;

#[derive(Debug, Serialize)]
pub struct AvailableJourneyResponse {
    pub id: Uuid,
    pub origin_city: String,
    pub destination_city: String,
    pub pickup_area: PickupArea,
    pub departure_time: DateTime<Utc>,
    pub available_seats: i32,
    pub has_driver: bool,
    pub price_per_seat: i64,
}

/// List available journeys for booking
pub async fn list_journeys(
    State(state): State<AppState>,
) -> AppResult<Json<Vec<AvailableJourneyResponse>>> {
    let now = Utc::now();
    // Filtered here rather than in SQL: a query containing the current time would
    // be different on every request, so it could never be answered from the cache.
    // Earliest first: every journey listed is still to come
    let journeys: Vec<journey::Model> = journey::Entity::find()
        .order_by_asc(journey::Column::DepartureTime)
        .order_by_asc(journey::Column::Id)
        .all(&state.db)
        .await?
        .into_iter()
        .filter(|j| j.takes_bookings(now))
        .collect();
    let cities = Cities::load(&state.db).await?;
    let journey_ids: Vec<Uuid> = journeys.iter().map(|j| j.id).collect();
    let booked_seats = shared::booked_seats(&state.db, &journey_ids).await?;

    let responses = journeys
        .into_iter()
        .map(|j| {
            let origin = cities.get(j.origin_city_id)?;
            Ok(AvailableJourneyResponse {
                id: j.id,
                origin_city: origin.name.clone(),
                destination_city: cities.name(j.destination_city_id)?,
                pickup_area: PickupArea::from(origin),
                departure_time: j.departure_time.with_timezone(&Utc),
                available_seats: j.total_seats - booked_seats.get(&j.id).copied().unwrap_or(0),
                has_driver: j.driver_id.is_some(),
                price_per_seat: j.price_per_seat,
            })
        })
        .collect::<AppResult<_>>()?;

    Ok(Json(responses))
}

// ============ Booking Management ============

#[derive(Debug, Deserialize)]
pub struct CreateBookingRequest {
    pub journey_id: Uuid,
    pub seats: i32,
    pub pickup_lat: f64,
    pub pickup_lng: f64,
}

/// Create a booking
pub async fn create_booking(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Json(payload): Json<CreateBookingRequest>,
) -> AppResult<(StatusCode, Json<PaymentPageResponse>)> {
    let now = Utc::now();

    // Validate journey
    let journey = journey::Entity::find_by_id(payload.journey_id)
        .one(&state.db)
        .await?
        .ok_or_else(|| AppError::NotFound("Perjalanan tidak ditemukan".to_string()))?;

    let origin_city = city::Entity::find_by_id(journey.origin_city_id)
        .one(&state.db)
        .await?
        .ok_or_else(|| AppError::Internal("Origin city not found".to_string()))?;
    let held = shared::booked_seats(&state.db, &[journey.id])
        .await?
        .get(&journey.id)
        .copied()
        .unwrap_or(0);
    // An expired, rejected, failed or cancelled booking on this journey stays as
    // it is; only a paid or pending one stops the traveller from booking again
    let active = booking::Entity::find()
        .filter(booking::Column::JourneyId.eq(journey.id))
        .filter(booking::Column::UserId.eq(claims.sub))
        .filter(booking::Column::PaymentStatus.is_in([PaymentStatus::Paid, PaymentStatus::Pending]))
        .one(&state.db)
        .await?;

    check_new_booking(&NewBooking {
        journey: &journey,
        origin_city: &origin_city,
        seats: payload.seats,
        pickup_lat: payload.pickup_lat,
        pickup_lng: payload.pickup_lng,
        held,
        active: active.map(|b| b.payment_status),
        now,
    })?;

    let amount = payment::total_price(&journey, payload.seats)?;
    let booking_id = Uuid::new_v4();

    let mut new_booking = booking::ActiveModel {
        id: Set(booking_id),
        journey_id: Set(journey.id),
        user_id: Set(claims.sub),
        seats: Set(payload.seats),
        pickup_lat: Set(payload.pickup_lat),
        pickup_lng: Set(payload.pickup_lng),
        created_at: Set(now.into()),
        pickup_status: Set(PickupStatus::Pending),
        payment_status: Set(PaymentStatus::Paid),
        amount: Set(0),
        payment_order_id: Set(None),
        payment_token: Set(None),
        payment_url: Set(None),
        payment_expires_at: Set(None),
        paid_at: Set(Some(now.into())),
        payment_method: Set(None),
    };

    if amount > 0 {
        let traveller = user::Entity::find_by_id(claims.sub)
            .one(&state.db)
            .await?
            .ok_or_else(|| AppError::Unauthorized("Akun tidak ditemukan".to_string()))?;
        payment::new_payment_attempt(&state, booking_id, &journey, payload.seats, &traveller)
            .await?
            .apply_to(&state, &mut new_booking, booking_id, amount);
    }

    let saved = new_booking.insert(&state.db).await?;

    Ok((StatusCode::CREATED, Json(PaymentPageResponse::of(&saved))))
}

/// List user's bookings
pub async fn my_bookings(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
) -> AppResult<Json<Vec<BookingResponse>>> {
    let mut tickets = shared::tickets(&state.db, claims.sub, None).await?;

    // By journey departure time, latest first
    tickets.sort_by(|a, b| b.departure_time.cmp(&a.departure_time).then(a.id.cmp(&b.id)));

    Ok(Json(tickets))
}
