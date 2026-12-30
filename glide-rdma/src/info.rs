// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

//! Ownership and traversal of libfabric's `fi_info` lists.

use std::ffi::CStr;
use std::ptr::NonNull;

use glide_libfabric_sys::bindgen::{
    fi_allocinfo, fi_domain_attr, fi_dupinfo, fi_freeinfo, fi_info,
};

use crate::error::RdmaError;

/// An `fi_info` list from `fi_getinfo`, `fi_dupinfo` or `fi_allocinfo`, freed
/// with `fi_freeinfo` on drop.
#[derive(Debug)]
pub(crate) struct InfoList(NonNull<fi_info>);

impl InfoList {
    /// Take ownership of a list, or `None` for null.
    ///
    /// # Safety
    ///
    /// A non-null `list` must be a valid, exclusively owned libfabric allocation
    /// that can be released with `fi_freeinfo`.
    pub(crate) unsafe fn from_raw(list: *mut fi_info) -> Option<Self> {
        NonNull::new(list).map(Self)
    }

    /// A fresh entry for `fi_getinfo` hints, with its attributes allocated.
    pub(crate) fn hints() -> Result<Self, RdmaError> {
        // SAFETY: `fi_allocinfo` returns null or an owned entry.
        let hints = unsafe { Self::from_raw(fi_allocinfo()) }.ok_or_else(|| RdmaError::Fabric {
            operation: "fi_allocinfo",
            message: "returned null".into(),
            errno: None,
        })?;
        // libfabric allocates all three, but a null one would be written through.
        let head = hints.head().as_raw();
        if head.ep_attr.is_null() || head.domain_attr.is_null() || head.fabric_attr.is_null() {
            return Err(RdmaError::Fabric {
                operation: "fi_allocinfo",
                message: "returned an entry without its attributes".into(),
                errno: None,
            });
        }
        Ok(hints)
    }

    pub(crate) fn head(&self) -> Info<'_> {
        Info {
            // SAFETY: the list is live until `self` drops, and only read through `&self`.
            entry: unsafe { self.0.as_ref() },
        }
    }

    /// The head entry, for libfabric calls that take a non-const `fi_info`.
    ///
    /// The pointer is valid only while this list lives. Uses must not conflict
    /// with borrowed views, and mutations must preserve traversal and `fi_freeinfo`.
    pub(crate) fn as_mut_ptr(&mut self) -> *mut fi_info {
        self.0.as_ptr()
    }
}

impl Drop for InfoList {
    fn drop(&mut self) {
        // SAFETY: owned since `from_raw`, and freed only here.
        unsafe { fi_freeinfo(self.0.as_ptr()) };
    }
}

/// One entry of a live `fi_info` list.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Info<'a> {
    entry: &'a fi_info,
}

impl<'a> Info<'a> {
    /// Duplicate this entry and its attributes independently of the rest of the list.
    pub(crate) fn duplicate(self) -> Result<InfoList, RdmaError> {
        // SAFETY: `self` borrows a live entry. fi_dupinfo returns null or an owned copy.
        unsafe { InfoList::from_raw(fi_dupinfo(self.entry)) }.ok_or_else(|| RdmaError::Fabric {
            operation: "fi_dupinfo",
            message: "returned null".into(),
            errno: None,
        })
    }

    /// This entry and every one after it, in order.
    fn entries(self) -> impl Iterator<Item = Info<'a>> {
        std::iter::successors(Some(self), |info| {
            // SAFETY: `next` is null or an entry of the same live list.
            unsafe { info.entry.next.as_ref() }.map(|entry| Info { entry })
        })
    }

    /// The domain attributes, or `None` if they are null.
    pub(crate) fn domain_attr(self) -> Option<&'a fi_domain_attr> {
        // SAFETY: libfabric keeps a non-null `domain_attr` allocated for as long
        // as its entry.
        unsafe { self.entry.domain_attr.as_ref() }
    }

    /// The fabric domain name, or `None` if the entry has no readable name.
    fn domain_name(self) -> Option<&'a str> {
        let name = self.domain_attr()?.name;
        if name.is_null() {
            return None;
        }
        // SAFETY: libfabric names are NUL-terminated and live as long as their entry.
        unsafe { CStr::from_ptr(name) }.to_str().ok()
    }

    /// Distinct domain names in the order libfabric returned them.
    pub(crate) fn domain_names(self) -> Vec<String> {
        let mut names = Vec::new();
        for name in self.entries().filter_map(Info::domain_name) {
            if !names.iter().any(|existing| existing == name) {
                names.push(name.to_owned());
            }
        }
        names
    }

    pub(crate) fn select_domain(self, name: &str) -> Option<Self> {
        self.entries()
            .find(|entry| entry.domain_name() == Some(name))
    }

    pub(crate) fn as_raw(self) -> &'a fi_info {
        self.entry
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{FabricConfig, Provider};
    use crate::endpoint::query_info;
    use std::ptr;

    #[test]
    fn a_null_list_has_no_owner() {
        // SAFETY: null is allowed.
        assert!(unsafe { InfoList::from_raw(ptr::null_mut()) }.is_none());
    }

    #[test]
    fn an_entry_without_domain_attributes_is_skipped() {
        let mut attributes = fi_domain_attr {
            name: c"eth0".as_ptr().cast_mut(),
            ..Default::default()
        };
        let mut named = fi_info {
            domain_attr: &raw mut attributes,
            ..Default::default()
        };
        let missing = fi_info {
            next: &raw mut named,
            ..Default::default()
        };
        let head = Info { entry: &missing };

        assert!(head.domain_attr().is_none());
        assert_eq!(head.domain_names(), ["eth0"]);
        let selected = head.select_domain("eth0").unwrap();
        assert!(ptr::eq(selected.entry, &named));
        assert!(head.select_domain("eth1").is_none());
    }

    #[test]
    fn a_duplicate_keeps_its_domain_after_the_query_list_is_dropped() {
        let list = query_info(&FabricConfig::new(Provider::Tcp)).expect("tcp should be available");
        let head = list.head();
        let name = head.domain_name().expect("tcp domain name").to_owned();
        let copy = head.duplicate().expect("fi_dupinfo");
        let copied = copy.head();
        assert!(copied.entry.next.is_null());
        assert_ne!(
            copied.domain_attr().unwrap().name,
            head.domain_attr().unwrap().name
        );

        drop(list);
        assert_eq!(copied.domain_name(), Some(name.as_str()));
    }
}
