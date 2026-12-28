//! What a client may use of what an app holds. The app names its resources and enforces the
//! answers; the broker only asks and remembers.

use std::collections::BTreeMap;

use app_actions::{Error, Grant, MOST_OFFERS, Offer};
use zbus::Connection;

use crate::consent::shown;
use crate::permissions::GrantStore;

/// Enough for a path or two identifiers, and little enough to keep many.
const LONGEST_RESOURCE: usize = 256;

/// `Change` includes `Read`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Access {
    Read,
    Change,
}

impl Access {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "read" => Some(Self::Read),
            "change" => Some(Self::Change),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Change => "change",
        }
    }
}

/// One thing the person may let a client use.
#[derive(Debug)]
pub(crate) struct Offered {
    pub(crate) resource: String,
    access: Access,
    title: String,
}

impl Offered {
    pub(crate) fn grant(&self) -> (String, Access) {
        (self.resource.clone(), self.access)
    }

    /// What the client could do with it.
    pub(crate) fn wish(&self) -> String {
        let verb = match self.access {
            Access::Read => "read",
            Access::Change => "read and change",
        };
        format!("{verb} “{}”", shown(&self.title))
    }
}

/// # Errors
///
/// When the offers do not follow the specification.
pub(crate) fn offered(offers: Vec<Offer>) -> Result<Vec<Offered>, Error> {
    if offers.is_empty() || offers.len() > MOST_OFFERS {
        return Err(Error::InvalidArguments(format!(
            "there are {} offers; there must be from 1 to {MOST_OFFERS}",
            offers.len()
        )));
    }
    let mut checked: Vec<Offered> = Vec::with_capacity(offers.len());
    for (resource, access, title) in offers {
        let access = access_to(&resource, &access)?;
        if checked.iter().any(|offer| offer.resource == resource) {
            return Err(Error::InvalidArguments(format!(
                "“{resource}” is offered twice"
            )));
        }
        checked.push(Offered {
            resource,
            access,
            title,
        });
    }
    Ok(checked)
}

/// # Errors
///
/// When the grants do not follow the specification.
pub(crate) fn created(created: Vec<Grant>) -> Result<Vec<(String, Access)>, Error> {
    if created.len() > MOST_OFFERS {
        return Err(Error::InvalidArguments(format!(
            "at most {MOST_OFFERS} resources fit in a call"
        )));
    }
    created
        .into_iter()
        .map(|(resource, access)| {
            let access = access_to(&resource, &access)?;
            Ok((resource, access))
        })
        .collect()
}

fn access_to(resource: &str, access: &str) -> Result<Access, Error> {
    if resource.is_empty() || resource.len() > LONGEST_RESOURCE {
        return Err(Error::InvalidArguments(format!(
            "a resource has from 1 to {LONGEST_RESOURCE} bytes"
        )));
    }
    Access::parse(access)
        .ok_or_else(|| Error::InvalidArguments(format!("“{access}” is not “read” or “change”")))
}

/// What one client may use of one app without another question.
#[derive(Debug)]
pub(crate) struct Grants {
    store: GrantStore,
    kept: BTreeMap<String, Access>,
}

impl Grants {
    pub(crate) async fn read(
        connection: &Connection,
        app: &str,
        client: &str,
    ) -> Result<Self, Error> {
        let (store, saved) = GrantStore::open(connection, app, client).await?;
        let kept = saved
            .iter()
            .filter_map(|saved| {
                let (access, resource) = saved.split_once(':')?;
                Some((resource.to_owned(), Access::parse(access)?))
            })
            .collect();
        Ok(Self { store, kept })
    }

    pub(crate) fn can_be_saved(&self) -> bool {
        self.store.exists()
    }

    pub(crate) fn cover(&self, offer: &Offered) -> bool {
        self.kept
            .get(&offer.resource)
            .is_some_and(|kept| *kept >= offer.access)
    }

    pub(crate) fn add(&mut self, new: impl IntoIterator<Item = (String, Access)>) {
        for (resource, access) in new {
            let kept = self.kept.entry(resource).or_insert(access);
            *kept = (*kept).max(access);
        }
    }

    pub(crate) async fn save(&self) -> Result<(), Error> {
        let kept: Vec<String> = self
            .kept
            .iter()
            .map(|(resource, access)| format!("{}:{resource}", access.as_str()))
            .collect();
        Ok(self.store.save(&kept).await?)
    }

    pub(crate) fn list(&self) -> Vec<Grant> {
        self.kept
            .iter()
            .map(|(resource, access)| (resource.clone(), access.as_str().to_owned()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer(resource: &str, access: &str) -> Offer {
        (resource.to_owned(), access.to_owned(), "Title".to_owned())
    }

    #[test]
    fn offers_outside_the_specification_are_refused() {
        assert!(offered(vec![offer("a", "read"), offer("b", "change")]).is_ok());
        let many = (0..=MOST_OFFERS).map(|n| offer(&n.to_string(), "read"));
        for wrong in [
            Vec::new(),
            vec![offer("", "read")],
            vec![offer(&"a".repeat(LONGEST_RESOURCE + 1), "read")],
            vec![offer("a", "destroy")],
            vec![offer("a", "read"), offer("a", "change")],
            many.collect(),
        ] {
            let count = wrong.len();
            assert!(offered(wrong).is_err(), "{count} offers");
        }
    }
}
