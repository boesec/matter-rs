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
    /// The controller and its nodes; a service in bridge mode has none.
    Controller,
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
    pub const ALL: [Self; 7] = [
        Self::Status,
        Self::Devices,
        Self::Controller,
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
            Self::Controller => "#/controller",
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
            Self::Controller => "Controller",
            Self::Pairing => "Pairing",
            Self::Adapters => "Adapters",
            Self::DeviceSetup => "Device setup",
            Self::Config => "Configuration",
        }
    }

    /// Whether the navigation offers the page: the controller's only while
    /// [`Presence::is_offered`] says so. Its address stays what it is, and the page then says
    /// why it is empty.
    ///
    /// [`Presence::is_offered`]: crate::controller::Presence::is_offered
    #[must_use]
    pub const fn is_offered(self, controller: bool) -> bool {
        controller || !matches!(self, Self::Controller)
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
    fn the_controller_is_offered_only_where_there_is_one() {
        let titles = |has_controller: bool| -> Vec<&str> {
            Page::ALL
                .into_iter()
                .filter(|page| page.is_offered(has_controller))
                .map(Page::title)
                .collect()
        };
        assert_eq!(titles(true)[1..4], ["Devices", "Controller", "Pairing"]);
        assert_eq!(titles(false).len(), Page::ALL.len() - 1);
        assert!(!titles(false).contains(&"Controller"));
        assert_eq!(Page::from_fragment("#/controller"), Page::Controller);
    }

    #[test]
    fn anything_else_is_the_status_page() {
        for fragment in ["", "#", "#/", "#/nowhere", "/config", "#/config/x"] {
            assert_eq!(Page::from_fragment(fragment), Page::Status, "{fragment:?}");
        }
    }
}
