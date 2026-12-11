use axum::{extract::State, http::StatusCode, Extension};
use chrono::{DateTime, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, QueryOrder, Set};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::extract::{Json, Path};
use crate::handlers::shared::{self, Cities, JourneyDetail, PickupArea};
use crate::entities::{booking, city, journey, user};
use crate::entities::booking::{PaymentStatus, PickupStatus};
use crate::entities::journey::JourneyStatus;
use crate::entities::user::UserRole;
use crate::error::{AppError, AppResult};
use crate::utils::jwt::Claims;
use crate::AppState;

// ============ Journey Management ============

#[derive(Debug, Deserialize)]
pub struct CreateJourneyRequest {
    pub origin_city_id: i32,
    pub destination_city_id: i32,
    pub departure_time: DateTime<Utc>,
    pub total_seats: i32,
    pub price_per_seat: i64,
}

#[derive(Debug, Deserialize)]
pub struct UpdateJourneyRequest {
    pub origin_city_id: Option<i32>,
    pub destination_city_id: Option<i32>,
    pub departure_time: Option<DateTime<Utc>>,
    pub total_seats: Option<i32>,
    pub price_per_seat: Option<i64>,
}

fn validate_price(price: i64, max: i64) -> AppResult<()> {
    if !(0..=max).contains(&price) {
        return Err(AppError::BadRequest(format!(
            "Harga per kursi harus antara Rp 0 dan Rp {}",
            max
        )));
    }
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct JourneyResponse {
    pub id: Uuid,
    pub origin_city: String,
    pub destination_city: String,
    pub departure_time: DateTime<Utc>,
    pub total_seats: i32,
    pub booked_seats: i32,
    pub driver: Option<JourneyDriver>,
    pub status: JourneyStatus,
    pub price_per_seat: i64,
}

#[derive(Debug, Serialize)]
pub struct JourneyDriver {
    pub id: Uuid,
    pub name: String,
}

// ============ City Management ============

#[derive(Debug, Deserialize)]
pub struct UpdateStationRequest {
    pub station_name: String,
    pub station_lat: f64,
    pub station_lng: f64,
}

/// Maximum station name length, matching the `station_name` column
const MAX_STATION_NAME_CHARS: usize = 100;

#[derive(Debug, Deserialize)]
pub struct UpdatePickupAreaRequest {
    pub center_lat: f64,
    pub center_lng: f64,
    pub pickup_radius_km: f64,
}

/// Largest pickup radius an admin can set. Only a guard against typos (500 for 5):
/// the database merely requires the radius to be positive.
const MAX_PICKUP_RADIUS_KM: f64 = 50.0;

/// List all cities
pub async fn list_cities(State(state): State<AppState>) -> AppResult<Json<Vec<city::Model>>> {
    let cities = city::Entity::find()
        .order_by_asc(city::Column::Id)
        .all(&state.db)
        .await?;

    Ok(Json(cities))
}

/// Change a city's drop-off station (name and location)
pub async fn update_city_station(
    State(state): State<AppState>,
    Path(city_id): Path<i32>,
    Json(payload): Json<UpdateStationRequest>,
) -> AppResult<StatusCode> {
    let station_name = payload.station_name.trim();
    if station_name.is_empty() {
        return Err(AppError::BadRequest("Nama terminal tidak boleh kosong".to_string()));
    }
    if station_name.chars().count() > MAX_STATION_NAME_CHARS {
        return Err(AppError::BadRequest(format!(
            "Nama terminal maksimal {} karakter",
            MAX_STATION_NAME_CHARS
        )));
    }
    if !(-90.0..=90.0).contains(&payload.station_lat)
        || !(-180.0..=180.0).contains(&payload.station_lng)
    {
        return Err(AppError::BadRequest("Koordinat terminal tidak valid".to_string()));
    }

    let city_record = city::Entity::find_by_id(city_id)
        .one(&state.db)
        .await?
        .ok_or_else(|| AppError::NotFound("Kota tidak ditemukan".to_string()))?;

    let mut active: city::ActiveModel = city_record.into();
    active.station_name = Set(station_name.to_string());
    active.station_lat = Set(payload.station_lat);
    active.station_lng = Set(payload.station_lng);
    active.update(&state.db).await?;

    Ok(StatusCode::NO_CONTENT)
}

fn validate_pickup_area(area: &UpdatePickupAreaRequest) -> AppResult<()> {
    // `contains` and `>` are false for NaN, so those are refused too
    if !(-90.0..=90.0).contains(&area.center_lat) || !(-180.0..=180.0).contains(&area.center_lng) {
        return Err(AppError::BadRequest("Koordinat pusat kota tidak valid".to_string()));
    }
    if !(area.pickup_radius_km > 0.0 && area.pickup_radius_km <= MAX_PICKUP_RADIUS_KM) {
        return Err(AppError::BadRequest(format!(
            "Radius area jemput harus lebih dari 0 dan paling besar {} km",
            MAX_PICKUP_RADIUS_KM
        )));
    }
    Ok(())
}

/// Change a city's pickup area: the center and the radius around it that travellers
/// can be picked up within. Takes effect for new bookings at once; bookings already
/// made keep their pickup points, even if they now lie outside the area.
pub async fn update_city_pickup_area(
    State(state): State<AppState>,
    Path(city_id): Path<i32>,
    Json(payload): Json<UpdatePickupAreaRequest>,
) -> AppResult<StatusCode> {
    validate_pickup_area(&payload)?;

    let city_record = city::Entity::find_by_id(city_id)
        .one(&state.db)
        .await?
        .ok_or_else(|| AppError::NotFound("Kota tidak ditemukan".to_string()))?;

    let mut active: city::ActiveModel = city_record.into();
    active.center_lat = Set(payload.center_lat);
    active.center_lng = Set(payload.center_lng);
    active.pickup_radius_km = Set(payload.pickup_radius_km);
    active.update(&state.db).await?;

    Ok(StatusCode::NO_CONTENT)
}

/// List all journeys (admin)
pub async fn list_journeys(State(state): State<AppState>) -> AppResult<Json<Vec<JourneyResponse>>> {
    let journeys = journey::Entity::find()
        .order_by_desc(journey::Column::DepartureTime)
        .order_by_asc(journey::Column::Id)
        .all(&state.db)
        .await?;
    let cities = Cities::load(&state.db).await?;
    let drivers = user::Entity::find()
        .filter(user::Column::Role.eq(UserRole::Driver))
        .all(&state.db)
        .await?;
    let journey_ids: Vec<Uuid> = journeys.iter().map(|j| j.id).collect();
    let booked_seats = shared::booked_seats(&state.db, &journey_ids).await?;

    let responses = journeys
        .into_iter()
        .map(|j| {
            let driver = j.driver_id.and_then(|did| {
                drivers.iter().find(|d| d.id == did).map(|d| JourneyDriver {
                    id: d.id,
                    name: d.name.clone(),
                })
            });

            Ok(JourneyResponse {
                id: j.id,
                origin_city: cities.name(j.origin_city_id)?,
                destination_city: cities.name(j.destination_city_id)?,
                departure_time: j.departure_time.with_timezone(&Utc),
                total_seats: j.total_seats,
                booked_seats: booked_seats.get(&j.id).copied().unwrap_or(0),
                driver,
                status: j.status,
                price_per_seat: j.price_per_seat,
            })
        })
        .collect::<AppResult<_>>()?;

    Ok(Json(responses))
}

#[derive(Debug, Serialize)]
pub struct CreatedJourneyResponse {
    /// The rest the client already knows: it's what it sent, with no bookings,
    /// no driver and status Scheduled
    pub id: Uuid,
}

/// Create a new journey (admin)
pub async fn create_journey(
    State(state): State<AppState>,
    Json(payload): Json<CreateJourneyRequest>,
) -> AppResult<(StatusCode, Json<CreatedJourneyResponse>)> {
    // Validate cities
    let origin = city::Entity::find_by_id(payload.origin_city_id)
        .one(&state.db)
        .await?
        .ok_or_else(|| AppError::BadRequest("Kota asal tidak valid".to_string()))?;

    let dest = city::Entity::find_by_id(payload.destination_city_id)
        .one(&state.db)
        .await?
        .ok_or_else(|| AppError::BadRequest("Kota tujuan tidak valid".to_string()))?;

    if origin.id == dest.id {
        return Err(AppError::BadRequest(
            "Kota asal dan tujuan harus berbeda".to_string(),
        ));
    }

    validate_price(payload.price_per_seat, state.config.max_price_per_seat)?;

    let id = Uuid::new_v4();
    let journey = journey::ActiveModel {
        id: Set(id),
        origin_city_id: Set(payload.origin_city_id),
        destination_city_id: Set(payload.destination_city_id),
        departure_time: Set(payload.departure_time.into()),
        total_seats: Set(payload.total_seats),
        price_per_seat: Set(payload.price_per_seat),
        driver_id: Set(None),
        ..Default::default()
    };

    journey.insert(&state.db).await?;

    Ok((StatusCode::CREATED, Json(CreatedJourneyResponse { id })))
}

/// Update a journey (admin)
pub async fn update_journey(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(payload): Json<UpdateJourneyRequest>,
) -> AppResult<StatusCode> {
    let journey = journey::Entity::find_by_id(id)
        .one(&state.db)
        .await?
        .ok_or_else(|| AppError::NotFound("Perjalanan tidak ditemukan".to_string()))?;

    let mut active: journey::ActiveModel = journey.into();

    if let Some(origin_id) = payload.origin_city_id {
        city::Entity::find_by_id(origin_id)
            .one(&state.db)
            .await?
            .ok_or_else(|| AppError::BadRequest("Kota asal tidak valid".to_string()))?;
        active.origin_city_id = Set(origin_id);
    }

    if let Some(dest_id) = payload.destination_city_id {
        city::Entity::find_by_id(dest_id)
            .one(&state.db)
            .await?
            .ok_or_else(|| AppError::BadRequest("Kota tujuan tidak valid".to_string()))?;
        active.destination_city_id = Set(dest_id);
    }

    if let Some(time) = payload.departure_time {
        active.departure_time = Set(time.into());
    }

    if let Some(seats) = payload.total_seats {
        active.total_seats = Set(seats);
    }

    if let Some(price) = payload.price_per_seat {
        validate_price(price, state.config.max_price_per_seat)?;
        active.price_per_seat = Set(price);
    }

    active.update(&state.db).await?;

    Ok(StatusCode::NO_CONTENT)
}

/// Delete a journey (admin)
pub async fn delete_journey(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> AppResult<StatusCode> {
    let result = journey::Entity::delete_by_id(id).exec(&state.db).await?;

    if result.rows_affected == 0 {
        return Err(AppError::NotFound("Perjalanan tidak ditemukan".to_string()));
    }

    Ok(StatusCode::NO_CONTENT)
}

/// Assign a driver to a journey (admin)
#[derive(Debug, Deserialize)]
pub struct AssignDriverRequest {
    pub driver_id: Uuid,
}

pub async fn assign_driver(
    State(state): State<AppState>,
    Path(journey_id): Path<Uuid>,
    Json(payload): Json<AssignDriverRequest>,
) -> AppResult<StatusCode> {
    // Validate driver exists and has driver role
    let driver = user::Entity::find_by_id(payload.driver_id)
        .one(&state.db)
        .await?
        .ok_or_else(|| AppError::NotFound("Sopir tidak ditemukan".to_string()))?;

    if driver.role != UserRole::Driver {
        return Err(AppError::BadRequest("Pengguna ini bukan sopir".to_string()));
    }

    // Get journey
    let journey = journey::Entity::find_by_id(journey_id)
        .one(&state.db)
        .await?
        .ok_or_else(|| AppError::NotFound("Perjalanan tidak ditemukan".to_string()))?;

    let mut active: journey::ActiveModel = journey.into();
    active.driver_id = Set(Some(payload.driver_id));

    active.update(&state.db).await?;

    Ok(StatusCode::NO_CONTENT)
}

// ============ User Management ============

#[derive(Debug, Serialize)]
pub struct UserResponse {
    pub id: Uuid,
    pub email: String,
    pub name: String,
    pub role: UserRole,
    pub created_at: DateTime<Utc>,
}

/// List all users except the caller (admin), who can't change or delete their own account
pub async fn list_all_users(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
) -> AppResult<Json<Vec<UserResponse>>> {
    let users = user::Entity::find()
        .filter(user::Column::Id.ne(claims.sub))
        .order_by_asc(user::Column::CreatedAt)
        .order_by_asc(user::Column::Id)
        .all(&state.db)
        .await?;

    let responses: Vec<UserResponse> = users
        .into_iter()
        .map(|u| UserResponse {
            id: u.id,
            email: u.email,
            name: u.name,
            role: u.role,
            created_at: u.created_at.with_timezone(&Utc),
        })
        .collect();

    Ok(Json(responses))
}

/// List all drivers (admin)
#[derive(Debug, Serialize)]
pub struct DriverResponse {
    pub id: Uuid,
    pub email: String,
    pub name: String,
}

/// List all drivers (admin)
pub async fn list_drivers(State(state): State<AppState>) -> AppResult<Json<Vec<DriverResponse>>> {
    let drivers = user::Entity::find()
        .filter(user::Column::Role.eq(UserRole::Driver))
        .order_by_asc(user::Column::Name)
        .order_by_asc(user::Column::Id)
        .all(&state.db)
        .await?;

    let responses: Vec<DriverResponse> = drivers
        .into_iter()
        .map(|d| DriverResponse {
            id: d.id,
            email: d.email,
            name: d.name,
        })
        .collect();

    Ok(Json(responses))
}

/// Update user role (admin)
#[derive(Debug, Deserialize)]
pub struct UpdateRoleRequest {
    pub role: UserRole,
}

pub async fn update_user_role(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(user_id): Path<Uuid>,
    Json(payload): Json<UpdateRoleRequest>,
) -> AppResult<StatusCode> {
    // Like deleting it: changing their own role is only ever a mistake, and could
    // leave the app with no admin
    if user_id == claims.sub {
        return Err(AppError::Forbidden(
            "Anda tidak dapat mengubah role akun Anda sendiri".to_string(),
        ));
    }

    let user = user::Entity::find_by_id(user_id)
        .one(&state.db)
        .await?
        .ok_or_else(|| AppError::NotFound("Pengguna tidak ditemukan".to_string()))?;

    let old_role = user.role.clone();

    // Handle role change side effects
    if old_role == UserRole::Driver && payload.role != UserRole::Driver {
        // Unassign from all journeys (one UPDATE for all of them)
        journey::Entity::update_many()
            .col_expr(journey::Column::DriverId, Expr::value(Option::<Uuid>::None))
            .filter(journey::Column::DriverId.eq(user_id))
            .exec(&state.db)
            .await?;
    }

    if old_role == UserRole::Traveller && payload.role != UserRole::Traveller {
        // Delete all bookings (bookings belong to travellers)
        booking::Entity::delete_many()
            .filter(booking::Column::UserId.eq(user_id))
            .exec(&state.db)
            .await?;
    }

    let mut active: user::ActiveModel = user.into();
    active.role = Set(payload.role.clone());
    active.update(&state.db).await?;

    Ok(StatusCode::NO_CONTENT)
}

/// Delete any user account except the caller's own (admin)
pub async fn delete_user(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<Uuid>,
) -> AppResult<StatusCode> {
    // An admin can't delete their own account. That is only ever a mistake,
    // and it could leave the app with no admin who can log in.
    if id == claims.sub {
        return Err(AppError::Forbidden(
            "Anda tidak dapat menghapus akun Anda sendiri".to_string(),
        ));
    }

    let user = user::Entity::find_by_id(id)
        .one(&state.db)
        .await?
        .ok_or_else(|| AppError::NotFound("Pengguna tidak ditemukan".to_string()))?;

    // Handle cleanup based on role
    if user.role == UserRole::Driver {
        // Unassign from all journeys (one UPDATE for all of them)
        journey::Entity::update_many()
            .col_expr(journey::Column::DriverId, Expr::value(Option::<Uuid>::None))
            .filter(journey::Column::DriverId.eq(id))
            .exec(&state.db)
            .await?;
    }

    // Delete user's bookings (if any - travellers will have bookings)
    booking::Entity::delete_many()
        .filter(booking::Column::UserId.eq(id))
        .exec(&state.db)
        .await?;

    // Delete user
    user::Entity::delete_by_id(id).exec(&state.db).await?;

    Ok(StatusCode::NO_CONTENT)
}

// ============ Bookings Management (Admin) ============

#[derive(Debug, Serialize)]
pub struct BookingInfo {
    pub id: Uuid,
    pub user: BookingUser,
    /// Where the pickup point must be (for the traveller; an admin may move it anywhere)
    pub pickup_area: PickupArea,
    pub seats: i32,
    pub pickup_lat: f64,
    pub pickup_lng: f64,
    pub created_at: DateTime<Utc>,
    pub payment_status: PaymentStatus,
    pub amount: i64,
    pub payment_method: Option<String>,
    pub payment_order_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct BookingUser {
    pub name: String,
    pub email: String,
}

/// List all bookings (admin)
pub async fn list_all_bookings(
    State(state): State<AppState>,
) -> AppResult<Json<Vec<BookingInfo>>> {
    let bookings = booking::Entity::find()
        .order_by_asc(booking::Column::CreatedAt)
        .order_by_asc(booking::Column::Id)
        .all(&state.db)
        .await?;
    let users = user::Entity::find().all(&state.db).await?;
    let journeys = journey::Entity::find().all(&state.db).await?;
    let cities = Cities::load(&state.db).await?;

    let mut responses = Vec::new();
    for b in bookings {
        let Some(journey) = journeys.iter().find(|j| j.id == b.journey_id) else {
            continue;
        };
        let user = users.iter().find(|u| u.id == b.user_id);
        responses.push(BookingInfo {
            id: b.id,
            user: BookingUser {
                name: user.map(|u| u.name.clone()).unwrap_or_default(),
                email: user.map(|u| u.email.clone()).unwrap_or_default(),
            },
            pickup_area: PickupArea::from(cities.get(journey.origin_city_id)?),
            seats: b.seats,
            pickup_lat: b.pickup_lat,
            pickup_lng: b.pickup_lng,
            created_at: b.created_at.with_timezone(&Utc),
            payment_status: b.payment_status,
            amount: b.amount,
            payment_method: b.payment_method,
            payment_order_id: b.payment_order_id,
        });
    }

    Ok(Json(responses))
}

/// Delete any booking (admin). Doesn't refund.
pub async fn delete_booking(
    State(state): State<AppState>,
    Path(booking_id): Path<Uuid>,
) -> AppResult<StatusCode> {
    let result = booking::Entity::delete_by_id(booking_id)
        .exec(&state.db)
        .await?;

    if result.rows_affected == 0 {
        return Err(AppError::NotFound("Pesanan tidak ditemukan".to_string()));
    }

    Ok(StatusCode::NO_CONTENT)
}

/// Update booking (admin) - can change pickup point and/or seats
#[derive(Debug, Deserialize)]
pub struct UpdateBookingRequest {
    pub pickup_lat: Option<f64>,
    pub pickup_lng: Option<f64>,
    pub seats: Option<i32>,
}

pub async fn update_booking(
    State(state): State<AppState>,
    Path(booking_id): Path<Uuid>,
    Json(payload): Json<UpdateBookingRequest>,
) -> AppResult<StatusCode> {
    let booking_record = booking::Entity::find_by_id(booking_id)
        .one(&state.db)
        .await?
        .ok_or_else(|| AppError::NotFound("Pesanan tidak ditemukan".to_string()))?;

    let mut active: booking::ActiveModel = booking_record.clone().into();

    // Update pickup point (no validation - admin can set any location)
    if payload.pickup_lat.is_some() || payload.pickup_lng.is_some() {
        let new_lat = payload.pickup_lat.unwrap_or(booking_record.pickup_lat);
        let new_lng = payload.pickup_lng.unwrap_or(booking_record.pickup_lng);

        active.pickup_lat = Set(new_lat);
        active.pickup_lng = Set(new_lng);
    }

    // Update seats (admin can overbook)
    if let Some(new_seats) = payload.seats {
        if new_seats <= 0 {
            return Err(AppError::BadRequest("Jumlah kursi harus minimal 1".to_string()));
        }

        active.seats = Set(new_seats);
    }

    active.update(&state.db).await?;

    Ok(StatusCode::NO_CONTENT)
}

// ============ One Journey (admin) ============

/// A paid booking on the journey
#[derive(Debug, Serialize)]
pub struct AdminPassenger {
    pub id: Uuid,
    pub user: BookingUser,
    pub seats: i32,
    pub pickup_lat: f64,
    pub pickup_lng: f64,
    pub pickup_status: PickupStatus,
    pub created_at: DateTime<Utc>,
    pub amount: i64,
    pub payment_method: Option<String>,
}

/// A booking still waiting for payment: it holds its seats until paid or ended
#[derive(Debug, Serialize)]
pub struct UnpaidBooking {
    pub id: Uuid,
    pub user: BookingUser,
    pub seats: i32,
    pub pickup_lat: f64,
    pub pickup_lng: f64,
    pub created_at: DateTime<Utc>,
    pub amount: i64,
    pub payment_expires_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Serialize)]
pub struct AdminJourneyDetailResponse {
    #[serde(flatten)]
    pub journey: JourneyDetail,
    /// Seats held by paid bookings and bookings waiting for payment
    pub booked_seats: i32,
    /// For moving a booking's pickup point
    pub pickup_area: PickupArea,
    pub passengers: Vec<AdminPassenger>,
    pub unpaid_bookings: Vec<UnpaidBooking>,
}

/// Any journey, with its paid passengers and its bookings still waiting for payment
/// (admin). Unlike the driver version, there is no assignment check
pub async fn get_journey(
    State(state): State<AppState>,
    Path(journey_id): Path<Uuid>,
) -> AppResult<Json<AdminJourneyDetailResponse>> {
    let journey = journey::Entity::find_by_id(journey_id)
        .one(&state.db)
        .await?
        .ok_or_else(|| AppError::NotFound("Perjalanan tidak ditemukan".to_string()))?;

    let cities = Cities::load(&state.db).await?;
    let mut passengers = Vec::new();
    let mut unpaid_bookings = Vec::new();
    for (b, user) in shared::journey_bookings(
        &state.db,
        journey.id,
        &[PaymentStatus::Paid, PaymentStatus::Pending],
    )
    .await?
    {
        let user = BookingUser { name: user.name, email: user.email };
        let created_at = b.created_at.with_timezone(&Utc);
        if b.is_paid() {
            passengers.push(AdminPassenger {
                id: b.id,
                user,
                seats: b.seats,
                pickup_lat: b.pickup_lat,
                pickup_lng: b.pickup_lng,
                pickup_status: b.pickup_status,
                created_at,
                amount: b.amount,
                payment_method: b.payment_method,
            });
        } else {
            unpaid_bookings.push(UnpaidBooking {
                id: b.id,
                user,
                seats: b.seats,
                pickup_lat: b.pickup_lat,
                pickup_lng: b.pickup_lng,
                created_at,
                amount: b.amount,
                payment_expires_at: b.payment_expires_at.map(|t| t.with_timezone(&Utc)),
            });
        }
    }

    Ok(Json(AdminJourneyDetailResponse {
        journey: shared::journey_detail(&journey, &cities)?,
        booked_seats: shared::booked_seats(&state.db, &[journey.id])
            .await?
            .get(&journey.id)
            .copied()
            .unwrap_or(0),
        pickup_area: PickupArea::from(cities.get(journey.origin_city_id)?),
        passengers,
        unpaid_bookings,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(center_lat: f64, center_lng: f64, pickup_radius_km: f64) -> UpdatePickupAreaRequest {
        UpdatePickupAreaRequest { center_lat, center_lng, pickup_radius_km }
    }

    #[test]
    fn pickup_area_accepts_the_seeded_values_and_the_limits() {
        assert!(validate_pickup_area(&area(-10.1836, 123.6257, 5.0)).is_ok());
        assert!(validate_pickup_area(&area(-9.8684, 124.2861, 2.0)).is_ok());
        assert!(validate_pickup_area(&area(-90.0, 180.0, MAX_PICKUP_RADIUS_KM)).is_ok());
        assert!(validate_pickup_area(&area(90.0, -180.0, 0.1)).is_ok());
    }

    #[test]
    fn pickup_area_refuses_bad_coordinates() {
        assert!(validate_pickup_area(&area(90.1, 123.0, 5.0)).is_err());
        assert!(validate_pickup_area(&area(-90.1, 123.0, 5.0)).is_err());
        assert!(validate_pickup_area(&area(-10.0, 180.1, 5.0)).is_err());
        assert!(validate_pickup_area(&area(-10.0, -180.1, 5.0)).is_err());
        assert!(validate_pickup_area(&area(f64::NAN, 123.0, 5.0)).is_err());
    }

    #[test]
    fn pickup_area_refuses_bad_radii() {
        assert!(validate_pickup_area(&area(-10.0, 123.0, 0.0)).is_err());
        assert!(validate_pickup_area(&area(-10.0, 123.0, -1.0)).is_err());
        assert!(validate_pickup_area(&area(-10.0, 123.0, MAX_PICKUP_RADIUS_KM + 0.1)).is_err());
        assert!(validate_pickup_area(&area(-10.0, 123.0, f64::NAN)).is_err());
        assert!(validate_pickup_area(&area(-10.0, 123.0, f64::INFINITY)).is_err());
    }
}
