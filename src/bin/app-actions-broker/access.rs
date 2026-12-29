//! What a client may use of what an app holds. The app names its resources and enforces the
//! answers; the broker only asks and remembers.

use std::collections::BTreeMap;
use std::sync::Arc;

use app_actions::{AccessOptions, Error, Grant, MOST_OFFERS, Offer};
use tokio::sync::Mutex;
use zbus::message::Header;
use zbus::{Connection, interface};

use crate::consent::{About, Answer, Consent, Question, shown};
use crate::permissions::GrantStore;
use crate::running::{Asking, Ongoing, Running};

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
pub(crate) fn granted_by_app(created: Vec<Grant>) -> Result<Vec<(String, Access)>, Error> {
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

/// `io.github.app_actions.Access1`, for the apps that run an invocation.
#[derive(Debug)]
pub(crate) struct AccessBroker {
    running: Arc<Running>,
    consent: Arc<Consent>,
    /// One request at a time asks the person.
    asking: Mutex<()>,
    /// One change at a time to what the clients may use of the apps. Never held during a
    /// question.
    granting: Mutex<()>,
}

impl AccessBroker {
    pub(crate) fn new(running: Arc<Running>, consent: Arc<Consent>) -> Self {
        Self {
            running,
            consent,
            asking: Mutex::default(),
            granting: Mutex::default(),
        }
    }
}

#[interface(name = "io.github.app_actions.Access1")]
impl AccessBroker {
    #[zbus(out_args("granted"))]
    async fn request_access(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
        invocation: &str,
        offers: Vec<Offer>,
        options: AccessOptions,
    ) -> Result<Vec<String>, Error> {
        let mut ongoing = self.ongoing(&header, invocation)?;
        let offers = offered(offers)?;
        let asking = Arc::clone(&ongoing.asking);
        tokio::select! {
            granted = self.grant(connection, &asking, &offers, options.multiple == Some(true)) => {
                granted
            }
            () = ongoing.over() => Err(Error::Cancelled("the invocation ended".to_owned())),
        }
    }

    #[zbus(out_args("granted"))]
    async fn list_access(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
        invocation: &str,
    ) -> Result<Vec<Grant>, Error> {
        let asking = self.ongoing(&header, invocation)?.asking;
        let grants = Grants::read(connection, &asking.app.id, &asking.client_id).await?;
        Ok(grants.list())
    }

    async fn add_access(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
        invocation: &str,
        created: Vec<Grant>,
    ) -> Result<(), Error> {
        let asking = self.ongoing(&header, invocation)?.asking;
        let created = granted_by_app(created)?;
        let _turn = self.granting.lock().await;
        let mut grants = Grants::read(connection, &asking.app.id, &asking.client_id).await?;
        grants.add(created);
        grants.save().await
    }
}

impl AccessBroker {
    fn ongoing(&self, header: &Header<'_>, invocation: &str) -> Result<Ongoing, Error> {
        header
            .sender()
            .and_then(|sender| self.running.ongoing(sender.as_str(), invocation))
            .ok_or_else(|| Error::NotFound(format!("this app is not running “{invocation}”")))
    }

    /// The resources of `offers` the client may use, after asking the person if needed.
    async fn grant(
        &self,
        connection: &Connection,
        asking: &Asking,
        offers: &[Offered],
        multiple: bool,
    ) -> Result<Vec<String>, Error> {
        let read = || Grants::read(connection, &asking.app.id, &asking.client_id);
        let enough = |grants: &Grants| {
            let mut held = offers.iter().map(|offer| grants.cover(offer));
            if multiple {
                held.all(|held| held)
            } else {
                held.any(|held| held)
            }
        };
        let resources = |offers: &[&Offered]| -> Vec<String> {
            offers.iter().map(|offer| offer.resource.clone()).collect()
        };
        let mut grants = read().await?;
        let mut turn = None;
        if !enough(&grants) {
            // One at a time, so that two calls that need the same ask once.
            turn = Some(self.asking.lock().await);
            grants = read().await?;
        }
        let (held, missing): (Vec<&Offered>, Vec<&Offered>) =
            offers.iter().partition(|offer| grants.cover(offer));
        if turn.is_none() || enough(&grants) {
            return Ok(resources(&held));
        }
        let question = Question {
            client: &asking.client_name,
            process: &asking.process,
            app_id: &asking.app.id,
            app: &asking.app.name,
            about: About::Access {
                offers: &missing,
                multiple,
            },
        };
        let reply = self.consent.ask(&question, grants.can_be_saved()).await;
        let chosen: Vec<&Offered> = match reply.answer {
            Answer::No | Answer::Unanswered => Vec::new(),
            Answer::Once | Answer::Always => reply
                .chosen
                .iter()
                .filter_map(|index| missing.get(*index).copied())
                .collect(),
        };
        if reply.answer == Answer::Always && !chosen.is_empty() {
            let saved = async {
                let _change = self.granting.lock().await;
                // The app may have added some during the question.
                let mut grants = read().await?;
                grants.add(chosen.iter().map(|offer| offer.grant()));
                grants.save().await
            };
            if let Err(error) = saved.await {
                eprintln!("the answer was not remembered: {error}");
            }
        }
        let mut granted = resources(&held);
        granted.extend(resources(&chosen));
        Ok(granted)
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
