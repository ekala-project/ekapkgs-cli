pub mod ekapkgs {
    // The generated tonic server trait methods return Result<_, tonic::Status>
    // where Status is > 128 bytes. This is inherent to tonic and cannot be changed.
    #[allow(clippy::result_large_err)]
    pub mod v1 {
        tonic::include_proto!("ekapkgs.v1");
    }
}

pub mod signing;

pub use ekapkgs::v1::*;

impl B3Digest {
    /// The digest as a fixed-size array, or `None` if it is not 32 bytes.
    pub fn to_array(&self) -> Option<[u8; 32]> {
        self.digest.as_slice().try_into().ok()
    }
}

impl From<[u8; 32]> for B3Digest {
    fn from(digest: [u8; 32]) -> Self {
        Self {
            digest: digest.to_vec(),
        }
    }
}

impl From<&[u8; 32]> for B3Digest {
    fn from(digest: &[u8; 32]) -> Self {
        Self {
            digest: digest.to_vec(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn b3digest_array_round_trip() {
        let bytes = [7u8; 32];
        assert_eq!(B3Digest::from(bytes).to_array(), Some(bytes));
        assert_eq!(B3Digest::from(&bytes).to_array(), Some(bytes));
        assert_eq!(B3Digest { digest: vec![1, 2] }.to_array(), None);
    }
}
