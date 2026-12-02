//! Explicit project retirement of the serving host.
use crate::{Address, error::AppError, registry::operations};
operations! {
    capability ProjectRemoval;
    trait ProjectRemovalOperations {
        DeleteProject => delete_project(id: String, delete_files: Option<bool>, host_address: Option<crate::identity::ProjectAddress>)
          -> (), AppError; Host, Change; |_p| Address::Host;
          @channel [];
    }
}
