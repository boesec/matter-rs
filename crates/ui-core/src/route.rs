//! The pages of the UI and their addresses.
//!
//! The UI is one document; which page it shows is the fragment of its address (`#/status`),
//! so that the server serves one page whatever the user bookmarks, and a reload stays where
//! it was.

/// A page of the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Page {
    /// The state of the node and the adapters, and the last reload.
    Status,
    /// The bridged devices and whether they are reachable.
    Devices,
    /// The pairing data and, on request, the pairing codes.
    Pairing,
    /// The adapter instances, as forms.
    Adapters,
    /// The bridged devices and their mappings, as forms.
    DeviceSetup,
    /// The configuration file as text.
    Config,
}

impl Page {
    /// Every page, in the order of the navigation.
    pub const ALL: [Self; 6] = [
        Self::Status,
        Self::Devices,
        Self::Pairing,
        Self::Adapters,
        Self::DeviceSetup,
        Self::Config,
    ];

    /// The fragment that addresses the page, with its `#`.
    #[must_use]
    pub const fn fragment(self) -> &'static str {
        match self {
            Self::Status => "#/status",
            Self::Devices => "#/devices",
            Self::Pairing => "#/pairing",
            Self::Adapters => "#/adapters",
            Self::DeviceSetup => "#/device-setup",
            Self::Config => "#/config",
        }
    }

    /// The name of the page in the navigation.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Status => "Status",
            Self::Devices => "Devices",
            Self::Pairing => "Pairing",
            Self::Adapters => "Adapters",
            Self::DeviceSetup => "Device setup",
            Self::Config => "Configuration",
        }
    }

    /// The page a fragment addresses; the status page for none or an unknown one.
    #[must_use]
    pub fn from_fragment(fragment: &str) -> Self {
        Self::ALL
            .into_iter()
            .find(|page| page.fragment() == fragment)
            .unwrap_or(Self::Status)
    }
}

#[cfg(test)]
mod tests {
    use super::Page;

    #[test]
    fn every_page_has_its_own_fragment() {
        for page in Page::ALL {
            assert_eq!(Page::from_fragment(page.fragment()), page);
            assert!(page.fragment().starts_with("#/"));
            assert!(!page.title().is_empty());
        }
    }

    #[test]
    fn anything_else_is_the_status_page() {
        for fragment in ["", "#", "#/", "#/nowhere", "/config", "#/config/x"] {
            assert_eq!(Page::from_fragment(fragment), Page::Status, "{fragment:?}");
        }
    }
}
