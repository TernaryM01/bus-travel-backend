//! Payment endpoints: the traveller's pay, cancel and "Cek status" on a booking,
//! and Midtrans's notifications. The payment logic itself is in crate::payment.

use axum::{extract::State, http::StatusCode, Extension};
use chrono::Utc;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use uuid::Uuid;

use crate::entities::booking::{self, PaymentStatus};
use crate::error::{AppError, AppResult};
use crate::extract::{Json, Path};
use crate::handlers::shared::{self, BookingResponse, PaymentPageResponse};
use crate::midtrans::TransactionStatus;
use crate::payment;
use crate::utils::jwt::Claims;
use crate::AppState;

/// The booking's ticket, as the ticket list shows it, after a change
async fn ticket(state: &AppState, claims: &Claims, booking_id: Uuid) -> AppResult<Json<BookingResponse>> {
    shared::tickets(&state.db, claims.sub, Some(booking_id))
        .await?
        .pop()
        .map(Json)
        .ok_or_else(|| AppError::NotFound("Pesanan tidak ditemukan".to_string()))
}

async fn own_booking(state: &AppState, claims: &Claims, booking_id: Uuid) -> AppResult<booking::Model> {
    booking::Entity::find_by_id(booking_id)
        .filter(booking::Column::UserId.eq(claims.sub))
        .one(&state.db)
        .await?
        .ok_or_else(|| AppError::NotFound("Pesanan tidak ditemukan".to_string()))
}

/// The payment page of a booking still waiting for payment. A booking whose payment
/// ended (expired, rejected, failed) isn't paid again: the traveller makes a new booking.
pub async fn pay_booking(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(booking_id): Path<Uuid>,
) -> AppResult<Json<PaymentPageResponse>> {
    let booking = own_booking(&state, &claims, booking_id).await?;

    match booking.payment_status {
        PaymentStatus::Pending if booking.payment_deadline_passed(Utc::now()) => Err(AppError::Conflict(
            "Pembayaran Anda masih dikonfirmasi. Cek lagi sebentar lagi".to_string(),
        )),
        PaymentStatus::Pending => Ok(Json(PaymentPageResponse::of(&booking))),
        PaymentStatus::Paid => Err(AppError::Conflict("Pesanan ini sudah dibayar".to_string())),
        PaymentStatus::Cancelled => Err(AppError::Conflict("Pesanan ini sudah dibatalkan".to_string())),
        PaymentStatus::Expired | PaymentStatus::Rejected | PaymentStatus::Failed => Err(AppError::Conflict(
            "Pesanan ini sudah tidak bisa dibayar. Pesan lagi selama kursi masih ada".to_string(),
        )),
    }
}

/// Cancel an unpaid booking: its seats are free right away, once Midtrans
/// confirms the payment is stopped. If it turns out paid, it becomes Paid instead.
/// Answers with the updated ticket.
pub async fn cancel_booking(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(booking_id): Path<Uuid>,
) -> AppResult<Json<BookingResponse>> {
    let booking = own_booking(&state, &claims, booking_id).await?;
    if booking.payment_status != PaymentStatus::Pending {
        return Err(AppError::Conflict(match booking.payment_status {
            PaymentStatus::Paid => "Pesanan yang sudah dibayar tidak dapat dibatalkan".to_string(),
            _ => "Pesanan ini sudah tidak aktif".to_string(),
        }));
    }

    payment::cancel(&state, &booking).await?;

    ticket(&state, &claims, booking_id).await
}

/// Ask Midtrans for the payment's status now. Answers with the updated ticket.
pub async fn refresh_payment(
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
    Path(booking_id): Path<Uuid>,
) -> AppResult<Json<BookingResponse>> {
    let booking = own_booking(&state, &claims, booking_id).await?;
    if booking.payment_status == PaymentStatus::Pending {
        if let Some(order_id) = booking.payment_order_id.as_deref() {
            if let Some(status) = state.midtrans.transaction_status(order_id).await? {
                payment::apply_status(&state, &booking, status).await?;
            }
        }
    }
    ticket(&state, &claims, booking_id).await
}

pub async fn midtrans_notification(
    State(state): State<AppState>,
    Json(notification): Json<TransactionStatus>,
) -> AppResult<StatusCode> {
    if !state.midtrans.verify_signature(&notification) {
        tracing::warn!("Rejected a payment notification with a wrong signature (order {})", notification.order_id);
        return Err(AppError::Unauthorized("Tanda tangan notifikasi tidak valid".to_string()));
    }

    let Some(booking) = booking::Entity::find()
        .filter(booking::Column::PaymentOrderId.eq(notification.order_id.as_str()))
        .one(&state.db)
        .await?
    else {
        // 404 makes Midtrans retry, in case the booking isn't committed yet
        tracing::info!("Payment notification for unknown order {}", notification.order_id);
        return Err(AppError::NotFound("Pesanan tidak ditemukan".to_string()));
    };

    tracing::info!(
        "Payment notification: order {} is {}",
        notification.order_id, notification.transaction_status
    );
    payment::apply_status(&state, &booking, notification).await?;

    Ok(StatusCode::OK)
}
