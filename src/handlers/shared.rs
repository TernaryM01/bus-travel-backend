//! What more than one handler module needs. Handler modules use this instead of
//! importing from each other.

use std::collections::HashMap;

use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect};
use serde::Serialize;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::db::CachedDb;
use crate::entities::booking::PaymentStatus;
use crate::entities::journey::{JourneyStatus, BOOKING_CUTOFF};
use crate::entities::{booking, city, journey, user};
use crate::error::{AppError, AppResult};
use crate::utils::geo::is_within_radius;

// ============ Cities ============

/// All cities, to fill in journeys' origin and destination
pub struct Cities(HashMap<i32, city::Model>);

impl Cities {
    pub async fn load(db: &CachedDb) -> AppResult<Self> {
        let cities = city::Entity::find().all(db).await?;
        Ok(Self(cities.into_iter().map(|c| (c.id, c)).collect()))
    }

    /// Journeys can't point to a missing city (foreign key, and cities are never deleted)
    pub fn get(&self, id: i32) -> AppResult<&city::Model> {
        self.0
            .get(&id)
            .ok_or_else(|| AppError::Internal(format!("City {} not found", id)))
    }

    pub fn name(&self, id: i32) -> AppResult<String> {
        Ok(self.get(id)?.name.clone())
    }
}

/// Where a journey picks passengers up: around its origin city's center
#[derive(Debug, Serialize)]
pub struct PickupArea {
    pub center_lat: f64,
    pub center_lng: f64,
    pub radius_km: f64,
}

impl From<&city::Model> for PickupArea {
    fn from(c: &city::Model) -> Self {
        Self {
            center_lat: c.center_lat,
            center_lng: c.center_lng,
            radius_km: c.pickup_radius_km,
        }
    }
}

// ============ Booked Seats ============

/// Seats held (paid or pending payment) on each of the given journeys, counted
/// in a single query (`SELECT journey_id, SUM(seats) AS seats ... GROUP BY journey_id`).
/// Journeys without bookings are absent from the map.
pub async fn booked_seats(
    db: &CachedDb,
    journey_ids: &[Uuid],
) -> AppResult<HashMap<Uuid, i32>> {
    if journey_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let totals: Vec<(Uuid, i64)> = booking::Entity::find()
        .select_only()
        .column(booking::Column::JourneyId)
        .column_as(Expr::col(booking::Column::Seats).sum(), "seats")
        .filter(booking::Column::JourneyId.is_in(journey_ids.iter().copied()))
        .filter(booking::Column::PaymentStatus.is_in([PaymentStatus::Paid, PaymentStatus::Pending]))
        .group_by(booking::Column::JourneyId)
        .into_tuple()
        .all(db)
        .await?;

    // Postgres returns SUM of an INTEGER column as BIGINT; seat totals fit in i32.
    Ok(totals.into_iter().map(|(id, seats)| (id, seats as i32)).collect())
}

// ============ Traveller's Tickets (ticket list, booking, payment check and cancel) ============

#[derive(Debug, Serialize)]
pub struct BookingResponse {
    pub id: Uuid,
    /// For booking the same journey again
    pub journey_id: Uuid,
    pub origin_city: String,
    pub destination_city: String,
    pub departure_time: DateTime<Utc>,
    pub journey_status: JourneyStatus,
    pub seats: i32,
    pub pickup_lat: f64,
    pub pickup_lng: f64,
    pub payment_status: PaymentStatus,
    pub amount: i64,
    pub payment_expires_at: Option<DateTime<Utc>>,
    pub payment_method: Option<String>,
    /// Pending bookings only: whether it can still be paid (and cancelled). After the
    /// deadline it waits for Midtrans to confirm the outcome.
    pub can_pay: Option<bool>,
    /// Expired or rejected bookings only: whether a new booking with the same seats and
    /// pickup point would be accepted now
    pub can_book_again: Option<bool>,
}

/// A booking someone wants to make, with what the check needs to know about the journey
pub struct NewBooking<'a> {
    pub journey: &'a journey::Model,
    pub origin_city: &'a city::Model,
    pub seats: i32,
    pub pickup_lat: f64,
    pub pickup_lng: f64,
    /// Seats already held on the journey (paid or pending)
    pub held: i32,
    /// The traveller's own paid or pending booking on this journey, if any
    pub active: Option<PaymentStatus>,
    pub now: DateTime<Utc>,
}

/// Whether the booking can be made. Creating a booking refuses with this error, and
/// the ticket list uses the same check to say whether an expired ticket can be booked again.
pub fn check_new_booking(b: &NewBooking) -> AppResult<()> {
    // The client removes a journey it's told is closed
    if b.journey.past_booking_cutoff(b.now) {
        return Err(AppError::Coded {
            status: StatusCode::BAD_REQUEST,
            message: format!("Pemesanan ditutup {} jam sebelum keberangkatan", BOOKING_CUTOFF.num_hours()),
            code: "journey_closed",
            extra: Map::new(),
        });
    }

    // Bookings close once the driver starts picking up passengers
    if b.journey.status != JourneyStatus::Scheduled {
        return Err(AppError::Coded {
            status: StatusCode::CONFLICT,
            message: "Perjalanan ini sudah tidak menerima pemesanan".to_string(),
            code: "journey_closed",
            extra: Map::new(),
        });
    }

    if b.seats <= 0 {
        return Err(AppError::BadRequest(
            "Minimal memesan 1 kursi".to_string(),
        ));
    }

    // The pickup point must be within the origin city's radius
    let city = b.origin_city;
    if !is_within_radius(b.pickup_lat, b.pickup_lng, city.center_lat, city.center_lng, city.pickup_radius_km) {
        return Err(AppError::BadRequest(format!(
            "Titik jemput harus dalam radius {} km dari pusat kota {}",
            city.pickup_radius_km, city.name
        )));
    }

    match b.active {
        Some(PaymentStatus::Paid) => {
            return Err(AppError::Conflict(
                "Anda sudah memesan tiket untuk perjalanan ini".to_string(),
            ));
        }
        Some(_) => {
            return Err(AppError::Conflict(
                "Anda sudah memesan kursi di perjalanan ini. Selesaikan pembayarannya di Tiket Saya".to_string(),
            ));
        }
        None => {}
    }

    // The client updates the journey's free seats from `seats_left`
    let available = (b.journey.total_seats - b.held).max(0);
    if b.seats > available {
        return Err(AppError::Coded {
            status: StatusCode::BAD_REQUEST,
            message: format!("Hanya tersisa {} kursi", available),
            code: "not_enough_seats",
            extra: Map::from_iter([("seats_left".to_string(), Value::from(available))]),
        });
    }

    Ok(())
}

/// The traveller's tickets, as their ticket list shows them: all of them, or only
/// the booking `only` (unsorted).
pub async fn tickets(db: &CachedDb, user_id: Uuid, only: Option<Uuid>) -> AppResult<Vec<BookingResponse>> {
    let now = Utc::now();
    // All the traveller's bookings, even for a single ticket: whether an expired one
    // can be booked again depends on their other bookings on the same journey
    let bookings = booking::Entity::find()
        .filter(booking::Column::UserId.eq(user_id))
        .all(db)
        .await?;
    let shown: Vec<&booking::Model> = bookings.iter().filter(|b| only.is_none_or(|id| b.id == id)).collect();
    if shown.is_empty() {
        return Ok(Vec::new());
    }

    let journeys = journey::Entity::find()
        .filter(journey::Column::Id.is_in(shown.iter().map(|b| b.journey_id)))
        .all(db)
        .await?;
    let cities = Cities::load(db).await?;
    let can_retry = |b: &booking::Model| matches!(b.payment_status, PaymentStatus::Expired | PaymentStatus::Rejected);
    let retry_journey_ids: Vec<Uuid> = shown.iter().filter(|b| can_retry(b)).map(|b| b.journey_id).collect();
    let held_seats = booked_seats(db, &retry_journey_ids).await?;

    let mut tickets = Vec::new();
    for b in shown {
        let Some(journey) = journeys.iter().find(|j| j.id == b.journey_id) else {
            continue;
        };
        let pending = b.payment_status == PaymentStatus::Pending;
        let can_book_again = if can_retry(b) {
            // The traveller's own paid or pending booking on the same journey, if any
            let active = bookings
                .iter()
                .find(|o| o.journey_id == b.journey_id && o.holds_seats())
                .map(|o| o.payment_status);
            Some(
                check_new_booking(&NewBooking {
                    journey,
                    origin_city: cities.get(journey.origin_city_id)?,
                    seats: b.seats,
                    pickup_lat: b.pickup_lat,
                    pickup_lng: b.pickup_lng,
                    held: held_seats.get(&journey.id).copied().unwrap_or(0),
                    active,
                    now,
                })
                .is_ok(),
            )
        } else {
            None
        };
        tickets.push(BookingResponse {
            id: b.id,
            journey_id: journey.id,
            origin_city: cities.name(journey.origin_city_id)?,
            destination_city: cities.name(journey.destination_city_id)?,
            departure_time: journey.departure_time.with_timezone(&Utc),
            journey_status: journey.status,
            seats: b.seats,
            pickup_lat: b.pickup_lat,
            pickup_lng: b.pickup_lng,
            payment_status: b.payment_status,
            amount: b.amount,
            payment_expires_at: if pending {
                b.payment_expires_at.map(|t| t.with_timezone(&Utc))
            } else {
                None
            },
            payment_method: b.payment_method.clone(),
            can_pay: pending.then(|| !b.payment_deadline_passed(now)),
            can_book_again,
        });
    }
    Ok(tickets)
}

// ============ Booking Payment (traveller's create and pay) ============

#[derive(Debug, Serialize)]
pub struct PaymentPageResponse {
    /// Where to pay; null when there is nothing to pay
    pub payment_url: Option<String>,
}

impl PaymentPageResponse {
    pub fn of(b: &booking::Model) -> Self {
        Self {
            payment_url: if b.payment_status == PaymentStatus::Pending { b.payment_url.clone() } else { None },
        }
    }
}

// ============ One Journey (driver and admin) ============

/// What the driver's and the admin's view of one journey have in common; each adds
/// the bookings and the city details its page needs.
#[derive(Debug, Serialize)]
pub struct JourneyDetail {
    pub origin_city: String,
    pub destination_city: String,
    pub departure_time: DateTime<Utc>,
    pub status: JourneyStatus,
}

/// Access checks are up to the caller.
pub fn journey_detail(journey: &journey::Model, cities: &Cities) -> AppResult<JourneyDetail> {
    Ok(JourneyDetail {
        origin_city: cities.name(journey.origin_city_id)?,
        destination_city: cities.name(journey.destination_city_id)?,
        departure_time: journey.departure_time.with_timezone(&Utc),
        status: journey.status,
    })
}

/// The journey's bookings with one of the given payment statuses, earliest booked
/// first, each with its traveller.
pub async fn journey_bookings(
    db: &CachedDb,
    journey_id: Uuid,
    statuses: &[PaymentStatus],
) -> AppResult<Vec<(booking::Model, user::Model)>> {
    let bookings: Vec<booking::Model> = booking::Entity::find()
        .filter(booking::Column::JourneyId.eq(journey_id))
        .filter(booking::Column::PaymentStatus.is_in(statuses.iter().copied()))
        .order_by_asc(booking::Column::CreatedAt)
        .order_by_asc(booking::Column::Id)
        .all(db)
        .await?;
    let users = user::Entity::find()
        .filter(user::Column::Id.is_in(bookings.iter().map(|b| b.user_id)))
        .all(db)
        .await?;

    // A booking's traveller always exists: deleting a user deletes their bookings
    Ok(bookings
        .into_iter()
        .filter_map(|b| {
            let user = users.iter().find(|u| u.id == b.user_id)?.clone();
            Some((b, user))
        })
        .collect())
}
