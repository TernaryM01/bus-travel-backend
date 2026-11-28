//! Booking payments. Safe to re-run (see db::request_txn): every attempt gets a
//! new order id, and pages from rolled-back attempts are never shown.
//!
//! Seats are released only after Midtrans confirms no money can arrive anymore:
//! at the deadline (a timer per booking) or when the traveller cancels, the
//! payment is stopped at Midtrans, or found to be already paid. If Midtrans
//! still hasn't answered when pickup starts or the scheduled departure time
//! passes, the booking becomes Failed.
//!
//! The HTTP endpoints are in handlers::payment (and booking creation in
//! handlers::traveller); this module is what they share.

use chrono::{DateTime, Duration, FixedOffset, Utc};
use rand::Rng;
use sea_orm::sea_query::Expr;
use sea_orm::{ActiveEnum, ColumnTrait, EntityTrait, QueryFilter, Set};
use uuid::Uuid;

use crate::entities::booking::{self, PaymentStatus};
use crate::entities::{city, journey, user};
use crate::error::{AppError, AppResult};
use crate::midtrans::{NewTransaction, Outcome, PageCancel, TransactionStatus};
use crate::AppState;

/// WITA, for departure times in item names
const WITA_OFFSET_SECS: i32 = 8 * 3600;

/// Wait before asking Midtrans again when it gave no definite answer
const RETRY_AFTER: std::time::Duration = std::time::Duration::from_secs(30);

pub struct PaymentAttempt {
    pub order_id: String,
    pub token: String,
    pub url: String,
    pub expires_at: DateTime<Utc>,
}

impl PaymentAttempt {
    /// Also starts the deadline timer (a no-op if the request is rolled back).
    pub fn apply_to(self, state: &AppState, active: &mut booking::ActiveModel, booking_id: Uuid, amount: i64) {
        schedule_deadline(state.clone(), booking_id, self.order_id.clone(), self.expires_at);
        active.payment_status = Set(PaymentStatus::Pending);
        active.amount = Set(amount);
        active.payment_order_id = Set(Some(self.order_id));
        active.payment_token = Set(Some(self.token));
        active.payment_url = Set(Some(self.url));
        active.payment_expires_at = Set(Some(self.expires_at.into()));
        active.paid_at = Set(None);
        active.payment_method = Set(None);
    }
}

pub async fn new_payment_attempt(
    state: &AppState,
    booking_id: Uuid,
    journey: &journey::Model,
    seats: i32,
    traveller: &user::Model,
) -> AppResult<PaymentAttempt> {
    let cities = city::Entity::find().all(&state.db).await?;
    let name_of = |id: i32| {
        cities.iter().find(|c| c.id == id).map(|c| c.name.clone()).unwrap_or_default()
    };
    let wita = FixedOffset::east_opt(WITA_OFFSET_SECS).expect("valid offset");
    let departure = journey.departure_time.with_timezone(&wita);

    // Midtrans rejects reused order ids
    let order_id = format!("{}-{:08x}", booking_id.simple(), rand::thread_rng().r#gen::<u32>());
    let start = Utc::now();
    let minutes = state.config.payment_hold_minutes;

    let snap = state
        .midtrans
        .create_transaction(NewTransaction {
            order_id: &order_id,
            item_id: journey.id.simple().to_string(),
            item_name: format!(
                "Tiket {}-{} {} WITA",
                name_of(journey.origin_city_id),
                name_of(journey.destination_city_id),
                departure.format("%d-%m-%Y, %H:%M")
            ),
            unit_price: journey.price_per_seat,
            quantity: seats,
            customer_name: &traveller.name,
            customer_email: &traveller.email,
            start,
            minutes,
            // Midtrans adds its own parameters; the tickets page checks this booking's payment
            finish_url: format!("{}/my-bookings?booking={}", state.config.frontend_url, booking_id),
        })
        .await?;

    Ok(PaymentAttempt {
        order_id,
        token: snap.token,
        url: snap.redirect_url,
        expires_at: start + Duration::minutes(minutes),
    })
}

pub fn total_price(journey: &journey::Model, seats: i32) -> AppResult<i64> {
    journey
        .price_per_seat
        .checked_mul(i64::from(seats))
        .ok_or_else(|| AppError::BadRequest("Total harga terlalu besar".to_string()))
}

/// Midtrans's definite answer about a payment.
enum Final {
    Paid(TransactionStatus),
    /// No money can arrive anymore
    Closed(PaymentStatus),
}

/// Stop a pending payment at Midtrans, or find out it already went through.
/// An error means no definite answer yet: the seats must stay held.
async fn stop_payment(state: &AppState, booking: &booking::Model, closed_as: PaymentStatus) -> AppResult<Final> {
    let (Some(order_id), Some(token)) = (booking.payment_order_id.as_deref(), booking.payment_token.as_deref()) else {
        return Err(AppError::Internal(format!("Pending booking {} has no Midtrans order", booking.id)));
    };
    // What Midtrans said last, for the log if no definite answer comes
    let mut last = String::new();
    for _ in 0..3 {
        match state.midtrans.transaction_status(order_id).await? {
            Some(status) => {
                last = match &status.fraud_status {
                    Some(fraud) => format!("transaction is {} (fraud status {fraud})", status.transaction_status),
                    None => format!("transaction is {}", status.transaction_status),
                };
                match status.outcome() {
                    Outcome::Paid => return Ok(Final::Paid(status)),
                    Outcome::Expired => return Ok(Final::Closed(closed_as)),
                    Outcome::Rejected => return Ok(Final::Closed(PaymentStatus::Rejected)),
                    Outcome::Pending => {
                        state.midtrans.expire(order_id).await?;
                        last.push_str(", asked Midtrans to expire it");
                    }
                    Outcome::Ignore => break,
                }
            }
            // No payment method chosen yet: close the page, then make sure no
            // payment started in the meantime
            None => match state.midtrans.cancel_page(token).await? {
                PageCancel::Closed => {
                    if state.midtrans.transaction_status(order_id).await?.is_none() {
                        return Ok(Final::Closed(closed_as));
                    }
                    last = "page closed, but a transaction had started".to_string();
                }
                PageCancel::TransactionInProgress => {
                    last = "no transaction yet, but closing the page says one is in progress".to_string();
                }
            },
        }
    }
    Err(AppError::Gateway(format!(
        "Midtrans gave no definite answer for order {order_id}; last: {last}"
    )))
}

/// Record Midtrans's answer, if the booking is still waiting for this order.
async fn record(state: &AppState, booking: &booking::Model, answer: Final) -> AppResult<()> {
    let update = booking::Entity::update_many()
        .filter(booking::Column::Id.eq(booking.id))
        .filter(booking::Column::PaymentStatus.eq(PaymentStatus::Pending))
        .filter(booking::Column::PaymentOrderId.eq(booking.payment_order_id.clone()));
    let update = match answer {
        Final::Paid(status) => {
            if status.amount_rupiah() != Some(booking.amount) {
                // Seats stay held: money may have been taken
                tracing::error!(
                    "Midtrans reports order {} paid with {}, but booking {} costs {}; left pending for an admin",
                    status.order_id, status.gross_amount, booking.id, booking.amount
                );
                return Ok(());
            }
            update
                .col_expr(booking::Column::PaymentStatus, PaymentStatus::Paid.as_enum())
                .col_expr(booking::Column::PaidAt, Expr::value(Some(DateTime::<FixedOffset>::from(Utc::now()))))
                .col_expr(booking::Column::PaymentMethod, Expr::value(status.payment_type))
        }
        Final::Closed(status) => update.col_expr(booking::Column::PaymentStatus, status.as_enum()),
    };
    update.exec(&state.db).await?;
    Ok(())
}

/// The traveller cancels a pending payment: stop it at Midtrans and record the
/// answer (Cancelled, or Paid if it went through just before).
pub async fn cancel(state: &AppState, booking: &booking::Model) -> AppResult<()> {
    let answer = stop_payment(state, booking, PaymentStatus::Cancelled).await?;
    record(state, booking, answer).await
}

/// Apply a status Midtrans reported (notification or "Cek status").
pub async fn apply_status(state: &AppState, booking: &booking::Model, status: TransactionStatus) -> AppResult<()> {
    if booking.payment_status != PaymentStatus::Pending {
        if status.outcome() == Outcome::Paid && !booking.is_paid() {
            tracing::error!(
                "Midtrans reports order {} paid, but booking {} is {:?}",
                status.order_id, booking.id, booking.payment_status
            );
        }
        return Ok(());
    }
    match status.outcome() {
        Outcome::Paid => record(state, booking, Final::Paid(status)).await,
        Outcome::Expired => record(state, booking, Final::Closed(PaymentStatus::Expired)).await,
        Outcome::Rejected => record(state, booking, Final::Closed(PaymentStatus::Rejected)).await,
        Outcome::Pending | Outcome::Ignore => Ok(()),
    }
}

/// Fires at a payment's deadline. Runs again after errors until Midtrans answers.
fn schedule_deadline(state: AppState, booking_id: Uuid, order_id: String, at: DateTime<Utc>) {
    tokio::spawn(async move {
        let wait = (at - Utc::now()).to_std().unwrap_or_default();
        tokio::time::sleep(wait).await;
        loop {
            match close_at_deadline(&state, booking_id, &order_id).await {
                Ok(()) => return,
                Err(e) => {
                    tracing::warn!("Closing payment of booking {booking_id} failed, retrying: {e}");
                    tokio::time::sleep(RETRY_AFTER).await;
                }
            }
        }
    });
}

async fn close_at_deadline(state: &AppState, booking_id: Uuid, order_id: &str) -> AppResult<()> {
    let Some(booking) = booking::Entity::find_by_id(booking_id).one(&state.db).await? else {
        return Ok(());
    };
    if booking.payment_status != PaymentStatus::Pending || booking.payment_order_id.as_deref() != Some(order_id) {
        return Ok(());
    }
    match stop_payment(state, &booking, PaymentStatus::Expired).await {
        Ok(answer) => record(state, &booking, answer).await,
        Err(e) => {
            let journey = journey::Entity::find_by_id(booking.journey_id).one(&state.db).await?;
            if journey.is_some_and(|j| j.departure_time.with_timezone(&Utc) > Utc::now()) {
                return Err(e);
            }
            // Same as when pickup starts: stop retrying, leave a late payment to an admin
            tracing::error!(
                "Payment of booking {booking_id} still unconfirmed after scheduled departure time, marked failed: {e}"
            );
            record(state, &booking, Final::Closed(PaymentStatus::Failed)).await
        }
    }
}

/// On startup: timers for every booking still waiting for payment.
pub async fn schedule_pending_deadlines(state: &AppState) -> AppResult<()> {
    let pending = booking::Entity::find()
        .filter(booking::Column::PaymentStatus.eq(PaymentStatus::Pending))
        .all(&state.db)
        .await?;
    for b in pending {
        if let (Some(order_id), Some(at)) = (b.payment_order_id, b.payment_expires_at) {
            schedule_deadline(state.clone(), b.id, order_id, at.with_timezone(&Utc));
        }
    }
    Ok(())
}
