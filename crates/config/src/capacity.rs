//! How many endpoints the node is sized for.
//!
//! The engine serves a bounded number of endpoints. The bound follows the configuration: the
//! endpoints the configured devices need, plus a headroom for devices that join while the node
//! runs, unless `[node] max_endpoints` sets it. In controller mode the derived limit has room
//! for the parts that are bridged on as well. A configuration whose devices need more than
//! the bound is refused when it is loaded, so that the node never starts with devices it cannot
//! serve.

use core::fmt;

/// The endpoints every node has besides its bridged devices: the root endpoint 0 and the
/// aggregator.
pub const FIXED_ENDPOINTS: usize = 2;

/// The headroom of a derived limit, in percent of the endpoints the configuration needs.
///
/// The headroom is room for devices added while the node runs. It costs no memory (the engine
/// allocates per endpoint that exists, not per endpoint it could take); it only bounds the node
/// to a size in proportion to what was configured. A quarter lets a configuration grow by a
/// room or two of devices before the limit has to be thought about.
pub const ENDPOINT_HEADROOM_PERCENT: usize = 25;

/// The smallest headroom of a derived limit, in endpoints: a small configuration still has room
/// for a handful of devices, composed ones included (a power strip with five sockets and its
/// parent takes six).
pub const MIN_ENDPOINT_HEADROOM: usize = 16;

/// The endpoints a derived limit has on top of the headroom in controller mode: room for the
/// parts of controlled devices that are bridged on, which the configuration does not list and
/// which each take one endpoint.
///
/// A fixed number, not one derived from the number of devices the controller may hold: that
/// would reserve far more than most installations need. Like the headroom it costs no memory
/// until an endpoint exists.
pub const CONTROLLER_ENDPOINT_SUPPLEMENT: usize = 32;

/// The most endpoints a node can have: endpoint numbers are 16 bits wide and the highest one is
/// reserved, which leaves `0` to `0xFFFE`.
pub const MAX_ENDPOINTS: usize = 0xFFFF;

/// The most device endpoints (endpoints of bridged devices and their parts, without endpoint 0
/// and the aggregator) with which Amazon Alexa was seen to commission the bridge.
///
/// An Echo reads the `PartsList` of endpoint 0 right after it has opened its first operational
/// session and, when the list is too long, gives up without a word: it disarms the fail-safe and
/// the Alexa app reports a setup error. Measured against an Echo Dot in December 2026: 99 device
/// endpoints (a list of 100) are commissioned, 107 (a list of 108) are not; where exactly the
/// limit lies in between is not known. Other bridge projects report limits of their own for
/// Alexa (the [Matterbridge README](https://github.com/Luligu/matterbridge/blob/main/README.md),
/// section Alexa; the
/// [1Home documentation](https://docs.netlify.1home.io/docs/en/server/matter-bridge/apps/amazon-alexa)).
/// Whether other controllers have limits of their own is not measured here.
pub const ALEXA_DEVICE_ENDPOINTS: usize = 99;

/// The warning for a configuration whose devices take more endpoints than Alexa was seen to
/// accept ([`ALEXA_DEVICE_ENDPOINTS`]); `None` for a configuration within that size.
///
/// `needed` counts endpoint 0 and the aggregator, as [`endpoints_needed`] does.
#[must_use]
pub fn alexa_size_warning(needed: usize) -> Option<String> {
    let devices = needed.saturating_sub(FIXED_ENDPOINTS);
    (devices > ALEXA_DEVICE_ENDPOINTS).then(|| {
        format!(
            "the devices and their parts take {devices} endpoints; Amazon Alexa was seen to \
             commission a bridge with {ALEXA_DEVICE_ENDPOINTS} device endpoints and to refuse \
             one with 107 (setup error in the Alexa app), so a bridge of this size may not \
             pair with Alexa. A composed device takes one \
             endpoint per part and one for itself; its parts configured as devices of their \
             own take one each"
        )
    })
}

/// The endpoints the node needs and the limit it runs with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndpointCapacity {
    /// The endpoints the configuration needs: endpoint 0, the aggregator, and those of every
    /// configured device and its parts.
    pub needed: usize,
    /// The most endpoints the node serves, endpoint 0 and the aggregator included.
    pub limit: usize,
    /// Whether the limit is `[node] max_endpoints` rather than derived from `needed`.
    pub configured: bool,
}

impl EndpointCapacity {
    /// The capacity for a configuration that needs `needed` endpoints (see
    /// [`endpoints_needed`]), with `max_endpoints` as the limit when it is set and
    /// [`derived_limit`] otherwise.
    ///
    /// # Errors
    ///
    /// [`CapacityError`] when the configuration needs more endpoints than the limit.
    pub fn new(needed: usize, max_endpoints: Option<usize>) -> Result<Self, CapacityError> {
        Self::within(needed, max_endpoints, derived_limit(needed))
    }

    /// [`new`](Self::new) for a node in controller mode: a derived limit has
    /// [`CONTROLLER_ENDPOINT_SUPPLEMENT`] endpoints more, for the parts that are bridged on. A
    /// `max_endpoints` that is set stays as it is.
    ///
    /// # Errors
    ///
    /// [`CapacityError`] when the configuration needs more endpoints than the limit.
    pub fn for_controller(
        needed: usize,
        max_endpoints: Option<usize>,
    ) -> Result<Self, CapacityError> {
        let derived = derived_limit(needed)
            .saturating_add(CONTROLLER_ENDPOINT_SUPPLEMENT)
            .min(MAX_ENDPOINTS);
        Self::within(needed, max_endpoints, derived)
    }

    /// The capacity with `max_endpoints` as the limit when it is set and `derived` otherwise.
    fn within(
        needed: usize,
        max_endpoints: Option<usize>,
        derived: usize,
    ) -> Result<Self, CapacityError> {
        let (limit, configured) = match max_endpoints {
            Some(limit) => (limit, true),
            None => (derived, false),
        };
        if needed > limit {
            return Err(CapacityError {
                needed,
                limit,
                configured,
            });
        }
        Ok(Self {
            needed,
            limit,
            configured,
        })
    }

    /// The capacity of a configuration without devices and without `max_endpoints`.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            needed: FIXED_ENDPOINTS,
            limit: FIXED_ENDPOINTS + MIN_ENDPOINT_HEADROOM,
            configured: false,
        }
    }

    /// How many endpoints may still be added while the node runs with the configured devices.
    #[must_use]
    pub const fn headroom(&self) -> usize {
        self.limit.saturating_sub(self.needed)
    }

    /// How many endpoints the bridged devices may take in all: the limit without endpoint 0 and
    /// the aggregator. This is the capacity the engine is started with.
    #[must_use]
    pub const fn bridged(&self) -> usize {
        self.limit.saturating_sub(FIXED_ENDPOINTS)
    }
}

/// A configuration that needs more endpoints than its limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapacityError {
    /// The endpoints the configuration needs.
    pub needed: usize,
    /// The limit it exceeds.
    pub limit: usize,
    /// Whether the limit is `[node] max_endpoints`; otherwise it is [`MAX_ENDPOINTS`].
    pub configured: bool,
}

impl fmt::Display for CapacityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { needed, limit, .. } = *self;
        let devices = needed.saturating_sub(FIXED_ENDPOINTS);
        write!(
            f,
            "the configuration needs {needed} endpoints (endpoint 0, the aggregator and \
             {devices} for the devices and their parts), "
        )?;
        if self.configured {
            write!(
                f,
                "but `node.max_endpoints` is {limit}; raise it to at least {needed}, or remove \
                 it so that the limit follows the configured devices"
            )
        } else {
            write!(
                f,
                "but a Matter node has at most {limit}; configure fewer devices"
            )
        }
    }
}

impl core::error::Error for CapacityError {}

/// The endpoints a configuration needs: [`FIXED_ENDPOINTS`] plus, for every device, what
/// `endpoints_per_device` yields for it (one for a single device; the parent and one per part
/// for a composed one).
#[must_use]
pub fn endpoints_needed(endpoints_per_device: impl IntoIterator<Item = usize>) -> usize {
    endpoints_per_device
        .into_iter()
        .fold(FIXED_ENDPOINTS, usize::saturating_add)
}

/// The limit derived for a configuration that needs `needed` endpoints: `needed` plus
/// [`ENDPOINT_HEADROOM_PERCENT`] of it, rounded up, and at least [`MIN_ENDPOINT_HEADROOM`]; never
/// more than [`MAX_ENDPOINTS`].
#[must_use]
pub fn derived_limit(needed: usize) -> usize {
    let headroom = needed
        .saturating_mul(ENDPOINT_HEADROOM_PERCENT)
        .div_ceil(100)
        .max(MIN_ENDPOINT_HEADROOM);
    needed.saturating_add(headroom).min(MAX_ENDPOINTS)
}

#[cfg(test)]
mod tests {
    use super::{
        CapacityError, EndpointCapacity, FIXED_ENDPOINTS, MAX_ENDPOINTS, MIN_ENDPOINT_HEADROOM,
        derived_limit, endpoints_needed,
    };

    #[test]
    fn no_devices_need_the_fixed_endpoints_and_get_the_minimum_headroom() {
        let needed = endpoints_needed([]);
        assert_eq!(needed, 2);
        let capacity = EndpointCapacity::new(needed, None).unwrap();
        assert_eq!(capacity, EndpointCapacity::empty());
        assert_eq!(capacity.limit, 18);
        assert_eq!(capacity.headroom(), MIN_ENDPOINT_HEADROOM);
        assert_eq!(capacity.bridged(), 16);
        assert!(!capacity.configured);
    }

    #[test]
    fn single_and_composed_devices_are_counted_with_their_parts() {
        // One single device.
        assert_eq!(endpoints_needed([1]), 3);
        // A single device and a composed one with three parts (parent and three children).
        assert_eq!(endpoints_needed([1, 4]), 7);
        let capacity = EndpointCapacity::new(7, None).unwrap();
        assert_eq!((capacity.needed, capacity.limit), (7, 23));
        assert_eq!(capacity.bridged(), 21);
    }

    #[test]
    fn headroom_is_a_quarter_rounded_up_once_that_exceeds_the_minimum() {
        // 64 endpoints: a quarter is exactly the minimum.
        assert_eq!(derived_limit(64), 80);
        // 65 endpoints: 16.25 rounds up to 17.
        assert_eq!(derived_limit(65), 82);
        // 250 single devices.
        assert_eq!(derived_limit(252), 315);
        assert_eq!(derived_limit(1000), 1250);
    }

    #[test]
    fn derived_limit_stops_at_the_endpoint_number_range() {
        assert_eq!(derived_limit(60_000), MAX_ENDPOINTS);
        assert_eq!(derived_limit(MAX_ENDPOINTS), MAX_ENDPOINTS);
        let capacity = EndpointCapacity::new(MAX_ENDPOINTS, None).unwrap();
        assert_eq!(capacity.headroom(), 0);

        let error = EndpointCapacity::new(MAX_ENDPOINTS + 1, None).unwrap_err();
        assert_eq!(
            error,
            CapacityError {
                needed: 65_536,
                limit: 65_535,
                configured: false
            }
        );
        assert_eq!(
            error.to_string(),
            "the configuration needs 65536 endpoints (endpoint 0, the aggregator and 65534 for \
             the devices and their parts), but a Matter node has at most 65535; configure fewer \
             devices"
        );
        assert_eq!(endpoints_needed([usize::MAX, 5]), usize::MAX);
    }

    #[test]
    fn a_controller_gets_room_for_parts_on_top_of_a_derived_limit() {
        for needed in [2, 7, 252] {
            let capacity = EndpointCapacity::for_controller(needed, None).unwrap();
            assert_eq!(capacity.limit, derived_limit(needed) + 32, "{needed}");
            assert!(!capacity.configured);
        }
        assert_eq!(EndpointCapacity::for_controller(2, None).unwrap().limit, 50);
        // The endpoint numbers still bound it.
        let capacity = EndpointCapacity::for_controller(60_000, None).unwrap();
        assert_eq!(capacity.limit, MAX_ENDPOINTS);
    }

    #[test]
    fn a_controller_keeps_a_limit_that_is_set() {
        for limit in [7, 20, 400] {
            assert_eq!(
                EndpointCapacity::for_controller(7, Some(limit)),
                EndpointCapacity::new(7, Some(limit))
            );
        }
        assert_eq!(
            EndpointCapacity::for_controller(7, Some(6)),
            EndpointCapacity::new(7, Some(6))
        );
    }

    #[test]
    fn override_above_the_need_is_the_limit() {
        let capacity = EndpointCapacity::new(7, Some(400)).unwrap();
        assert_eq!(
            capacity,
            EndpointCapacity {
                needed: 7,
                limit: 400,
                configured: true
            }
        );
        assert_eq!(capacity.headroom(), 393);
        assert_eq!(capacity.bridged(), 398);
    }

    #[test]
    fn override_equal_to_the_need_leaves_no_headroom() {
        let capacity = EndpointCapacity::new(7, Some(7)).unwrap();
        assert_eq!(capacity.headroom(), 0);
        assert_eq!(capacity.bridged(), 7 - FIXED_ENDPOINTS);
    }

    #[test]
    fn override_below_the_need_is_refused_with_need_and_limit() {
        let error = EndpointCapacity::new(7, Some(6)).unwrap_err();
        assert_eq!(
            error,
            CapacityError {
                needed: 7,
                limit: 6,
                configured: true
            }
        );
        assert_eq!(
            error.to_string(),
            "the configuration needs 7 endpoints (endpoint 0, the aggregator and 5 for the \
             devices and their parts), but `node.max_endpoints` is 6; raise it to at least 7, or \
             remove it so that the limit follows the configured devices"
        );
    }
}
