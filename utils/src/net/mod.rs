pub mod protocol;

/// Serialized browser origins shared by HTTP and HTTP/3 Extended CONNECT.
#[derive(Clone, Debug)]
pub enum BrowserOrigins {
    Any,
    Only(std::sync::Arc<[String]>),
}

impl BrowserOrigins {
    /// A native client may omit Origin. Never treat a malformed field as
    /// missing, or let two conflicting fields select different policies.
    pub fn allows_request<'a>(&self, mut values: impl Iterator<Item = &'a [u8]>) -> bool {
        let Some(origin) = values.next() else {
            return true;
        };
        values.next().is_none()
            && !origin.is_empty()
            && origin.iter().all(u8::is_ascii_graphic)
            && std::str::from_utf8(origin).is_ok_and(|s| self.allows(s))
    }

    pub fn allows(&self, origin: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Only(allowed) => allowed.iter().any(|entry| entry == origin),
        }
    }
}
