use chrono::{Duration, Utc};
use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

/// Bookings close this long before departure
pub const BOOKING_CUTOFF: Duration = Duration::hours(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum, Serialize, Deserialize)]
#[sea_orm(rs_type = "String", db_type = "Enum", enum_name = "journey_status")]
pub enum JourneyStatus {
    #[sea_orm(string_value = "scheduled")]
    Scheduled,
    #[sea_orm(string_value = "picking_up")]
    PickingUp,
    #[sea_orm(string_value = "in_transit")]
    InTransit,
    #[sea_orm(string_value = "finished")]
    Finished,
}

#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "journey")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Uuid,
    pub origin_city_id: i32,
    pub destination_city_id: i32,
    pub departure_time: DateTimeWithTimeZone,
    pub total_seats: i32,
    pub driver_id: Option<Uuid>,
    pub created_at: DateTimeWithTimeZone,
    pub status: JourneyStatus,
    /// Rupiah; 0 = free
    pub price_per_seat: i64,
}

impl Model {
    /// Departure is too close to book (or already past)
    pub fn past_booking_cutoff(&self, now: chrono::DateTime<Utc>) -> bool {
        self.departure_time.with_timezone(&Utc) <= now + BOOKING_CUTOFF
    }

    /// Still takes bookings: pickup hasn't started and departure isn't too close
    pub fn takes_bookings(&self, now: chrono::DateTime<Utc>) -> bool {
        self.status == JourneyStatus::Scheduled && !self.past_booking_cutoff(now)
    }
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {
    #[sea_orm(
        belongs_to = "super::city::Entity",
        from = "Column::OriginCityId",
        to = "super::city::Column::Id"
    )]
    OriginCity,
    #[sea_orm(
        belongs_to = "super::city::Entity",
        from = "Column::DestinationCityId",
        to = "super::city::Column::Id"
    )]
    DestinationCity,
    #[sea_orm(
        belongs_to = "super::user::Entity",
        from = "Column::DriverId",
        to = "super::user::Column::Id"
    )]
    Driver,
    #[sea_orm(has_many = "super::booking::Entity")]
    Bookings,
}

impl Related<super::booking::Entity> for Entity {
    fn to() -> RelationDef {
        Relation::Bookings.def()
    }
}

impl ActiveModelBehavior for ActiveModel {}
