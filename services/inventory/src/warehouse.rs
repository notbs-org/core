//! Inventory-owned warehouse configuration. Each warehouse and its bounded
//! location tree share one revision and one transactional write fence.
mod assistant_tools;
mod directory;
mod http;
pub(crate) mod journal;
mod kanban;
mod measured_run;
mod one_stock;
#[cfg(test)]
mod one_stock_tests;
mod relocation;
mod reservation;
pub(crate) mod shelf;
mod stock;
mod stock_age;
mod stock_count;
pub(super) mod stock_run;
mod store;
mod transfer;
mod usage;

pub(super) use http::routes;
pub(crate) use http::shelf as shelf_http;
pub(crate) use one_stock::{RECHECK, join_first, keep_joined, migrate, waits};
pub(crate) use stock::{
    draw_built, note_drawn, pool_row, put_home, return_built, serve_built, settle,
};
pub(crate) use store::{
    code_index, ensure_for_company, kept, lock_for_stock, names, of_company, provision,
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

const MAX_LOCATIONS: usize = 256;
const MAX_PAGE: usize = 50;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Reject {
    Missing,
    Conflict,
    Invalid,
}

#[derive(Clone, Serialize, Deserialize)]
struct Warehouse {
    id: Uuid,
    code: String,
    name: String,
    active: bool,
    revision: i32,
    linked_existing: bool,
}

#[derive(Clone, Serialize, Deserialize)]
struct Location {
    id: Uuid,
    code: String,
    name: String,
    parent_id: Option<Uuid>,
    active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    capacity: Option<usage::Capacity>,
}

#[derive(Serialize, Deserialize)]
struct Layout {
    warehouse: Warehouse,
    locations: Vec<Location>,
    /// The company's orders are booked in this warehouse, also when it has several.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    primary: bool,
}

impl Layout {
    fn new(id: Uuid, code: String, name: String, linked_existing: bool) -> Self {
        Self {
            warehouse: Warehouse {
                id,
                code,
                name,
                active: true,
                revision: 1,
                linked_existing,
            },
            locations: vec![Location {
                id: Uuid::new_v4(),
                code: "GENERAL".into(),
                name: "General".into(),
                parent_id: None,
                active: true,
                capacity: None,
            }],
            primary: false,
        }
    }

    /// The warehouse a company has without creating one. Its IDs follow from the company, so
    /// every reader and writer names the same warehouse before it is stored.
    fn first(tenant: Uuid, organization: Uuid) -> Self {
        let id = Uuid::new_v5(
            &organization,
            format!("first-warehouse:{tenant}").as_bytes(),
        );
        let mut layout = Self::new(id, "LAGER".into(), "Lager".into(), false);
        layout.locations[0].id = Uuid::new_v5(&id, b"GENERAL");
        layout.primary = true;
        layout
    }

    fn location(&self, id: Uuid) -> Result<&Location, Reject> {
        self.locations
            .iter()
            .find(|location| location.id == id)
            .ok_or(Reject::Missing)
    }

    fn advance(&mut self, expected: i32) -> Result<(), Reject> {
        if self.warehouse.revision != expected {
            return Err(Reject::Conflict);
        }
        self.warehouse.revision = expected.checked_add(1).ok_or(Reject::Conflict)?;
        Ok(())
    }

    fn validate_parent(
        &self,
        child: Uuid,
        mut parent: Option<Uuid>,
        active: bool,
    ) -> Result<(), Reject> {
        // A bounded walk also fails closed if stored data contains a loop.
        for _ in 0..=self.locations.len() {
            let Some(id) = parent else {
                return Ok(());
            };
            if id == child {
                return Err(Reject::Invalid);
            }
            let location = self.location(id).map_err(|_| Reject::Invalid)?;
            if active && !location.active {
                return Err(Reject::Conflict);
            }
            parent = location.parent_id;
        }
        Err(Reject::Invalid)
    }

    fn put_location(&mut self, location: Location) -> Result<(), Reject> {
        if location.active && !self.warehouse.active {
            return Err(Reject::Conflict);
        }
        self.validate_parent(location.id, location.parent_id, location.active)?;
        if !location.active
            && self
                .locations
                .iter()
                .any(|child| child.active && child.parent_id == Some(location.id))
        {
            return Err(Reject::Conflict);
        }
        if let Some(old) = self.locations.iter_mut().find(|old| old.id == location.id) {
            *old = location;
        } else {
            if self.locations.len() >= MAX_LOCATIONS
                || self.locations.iter().any(|old| old.code == location.code)
            {
                return Err(Reject::Conflict);
            }
            self.locations.push(location);
        }
        Ok(())
    }
}

fn valid_code(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= 32
        && code.as_bytes()[0].is_ascii_alphanumeric()
        && code
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || b"-_".contains(&byte))
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= 120
        && name.trim() == name
        && !name.chars().any(char::is_control)
}
