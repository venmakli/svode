//! Explicit project retirement of the serving host.
use crate::{error::AppError, registry::operations};
operations! {
    routes svode_protocol::routing::operations;
    trait ProjectRemovalOperations {
        DeleteProject => delete_project(id: String, delete_files: Option<bool>, host_address: Option<crate::identity::ProjectAddress>)
          -> (), AppError;
    }
}
