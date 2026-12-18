// Copyright 2025-2026 The Android Open Source Project
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use netsim_model::ChipError;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum ApError {
    #[error("AP not found: {0}")]
    ApNotFound(u32),
    #[error("AP with ID {0} already exists")]
    ApAlreadyExists(u32),
    #[error("Invalid Frame")]
    InvalidFrame,
    #[error("Chip error: {0}")]
    Chip(#[from] ChipError),
    #[error("Internal error: {0}")]
    Internal(Box<dyn std::error::Error + Send + Sync>),
}

impl From<crate::core_error::ApError> for ApError {
    fn from(err: crate::core_error::ApError) -> Self {
        match err {
            crate::core_error::ApError::ApNotFound(id) => Self::ApNotFound(id.into()),
            crate::core_error::ApError::ApAlreadyExists(id) => Self::ApAlreadyExists(id.into()),
            crate::core_error::ApError::InvalidFrame => Self::InvalidFrame,
            crate::core_error::ApError::Internal(inner) => Self::Internal(inner),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;
    use crate::{core_error::ApError as CoreApError, types::ApId};

    #[test]
    fn test_from_core_ap_error_preserves_all_variants() {
        assert!(matches!(ApError::from(CoreApError::ApNotFound(ApId(7))), ApError::ApNotFound(7)));
        assert!(matches!(
            ApError::from(CoreApError::ApAlreadyExists(ApId(42))),
            ApError::ApAlreadyExists(42)
        ));
        assert!(matches!(ApError::from(CoreApError::InvalidFrame), ApError::InvalidFrame));

        let converted =
            ApError::from(CoreApError::Internal(Box::new(io::Error::other("crypto failure"))));
        let ApError::Internal(inner) = converted else {
            panic!("expected ApError::Internal, got {converted:?}");
        };
        let io_err = inner.downcast_ref::<io::Error>().expect("inner io::Error preserved");
        assert_eq!(io_err.to_string(), "crypto failure");
    }
}
