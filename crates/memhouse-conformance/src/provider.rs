// SPDX-License-Identifier: Apache-2.0
//! The context-provider kit (G23): what the sync engine relies on a
//! [`ContextProvider`] for. A provider reads an outside system, so the kit needs that system
//! to act on: the provider's author gives a [`ProviderFixture`], an account of the system
//! (a local mock server, or recorded answers) in which the kit creates, changes and deletes
//! objects, and which it can make answer with a rate limit or a server error.
//!
//! The kit never touches a store and makes no request of its own: it only calls the provider
//! and the fixture.

use crate::{unless, Report};
use async_trait::async_trait;
use memhouse_core::provider::*;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// An account of the outside system for the kit to act on.
#[async_trait]
pub trait ProviderFixture: Send + Sync {
    /// A connector to the account with the valid credential.
    fn provider(&self) -> Arc<dyn ContextProvider>;
    /// A connector with another credential, which the account refuses.
    fn provider_with(&self, credential: &str) -> Arc<dyn ContextProvider>;
    /// The valid credential: the kit checks that nothing the provider returns shows it.
    fn credential(&self) -> String;
    /// The object type the kit works with: one that has a subject of its own.
    fn object(&self) -> &'static str;
    /// Create `n` objects of that type; their ids.
    async fn create(&self, n: usize) -> Vec<String>;
    /// Change one so that at least one of its facts reads differently.
    async fn change(&self, id: &str);
    /// Delete one, the way the outside system deletes.
    async fn delete(&self, id: &str);
    /// The next `requests` requests are answered with HTTP 429 and this `Retry-After`.
    async fn throttle(&self, requests: usize, retry_after_secs: u64);
    /// The next `requests` requests are answered with a server error.
    async fn fail(&self, requests: usize);
}

/// The pages of one drain, and where it ended.
struct Drained {
    changes: Vec<Change>,
    cursor: Option<String>,
    largest_page: usize,
    cursors: Vec<String>,
}

async fn drain(p: &dyn ContextProvider, from: Option<String>, limit: usize) -> anyhow::Result<Drained> {
    let mut d = Drained { changes: vec![], cursor: from, largest_page: 0, cursors: vec![] };
    for _ in 0..500 {
        let page = p.pull(d.cursor.as_deref(), limit).await.map_err(|e| anyhow::anyhow!("pull failed: {e}"))?;
        d.largest_page = d.largest_page.max(page.changes.len());
        d.changes.extend(page.changes);
        d.cursors.push(page.next_cursor.clone());
        d.cursor = Some(page.next_cursor);
        if page.done {
            return Ok(d);
        }
    }
    anyhow::bail!("500 pages were pulled and the provider never said it was done")
}

fn upserts<'a>(changes: &'a [Change], object: &str) -> HashMap<String, &'a ExternalItem> {
    // The last state handed over for each object.
    changes
        .iter()
        .filter_map(|c| match c {
            Change::Upsert(i) if i.object.object == object => Some((i.object.id.clone(), i)),
            _ => None,
        })
        .collect()
}

fn item_problem(i: &ExternalItem) -> Option<String> {
    let mut facets = HashSet::new();
    if i.object.id.trim().is_empty() || i.object.object.trim().is_empty() {
        return Some("an item without an object type or id".into());
    }
    for f in &i.facts {
        if f.facet.trim().is_empty() || f.content.trim().is_empty() {
            return Some(format!("{} {}: a fact without a facet or without text", i.object.object, i.object.id));
        }
        if !facets.insert(&f.facet) {
            return Some(format!("{} {}: the facet {:?} twice", i.object.object, i.object.id, f.facet));
        }
    }
    None
}

async fn snapshot_ids(p: &dyn ContextProvider, object: &str) -> anyhow::Result<HashSet<String>> {
    let (mut ids, mut cursor) = (HashSet::new(), None::<String>);
    for _ in 0..500 {
        let page = p.snapshot(object, cursor.as_deref()).await.map_err(|e| anyhow::anyhow!("snapshot failed: {e}"))?;
        ids.extend(page.ids);
        match page.next_cursor {
            Some(c) => cursor = Some(c),
            None => return Ok(ids),
        }
    }
    anyhow::bail!("the snapshot did not end within 500 pages")
}

/// The provider under the kit, with everything it returns kept as it came: every cursor and
/// every error of every pull and snapshot, whatever check made the call and whether or not
/// a later call failed. The credential is looked for in all of it.
struct Recording {
    inner: Arc<dyn ContextProvider>,
    cursors: std::sync::Mutex<Vec<String>>,
    errors: std::sync::Mutex<Vec<String>>,
}

impl Recording {
    fn error(&self, e: &ProviderError) {
        self.errors.lock().expect("the recorded errors").push(format!("{e:?} {e}"));
    }
}

#[async_trait]
impl ContextProvider for Recording {
    fn descriptor(&self) -> Descriptor {
        self.inner.descriptor()
    }

    async fn pull(&self, cursor: Option<&str>, limit: usize) -> Result<Page, ProviderError> {
        let page = self.inner.pull(cursor, limit).await;
        match &page {
            Ok(p) => self.cursors.lock().expect("the recorded cursors").push(p.next_cursor.clone()),
            Err(e) => self.error(e),
        }
        page
    }

    async fn snapshot(&self, object: &str, cursor: Option<&str>) -> Result<IdPage, ProviderError> {
        let page = self.inner.snapshot(object, cursor).await;
        match &page {
            Ok(p) => self.cursors.lock().expect("the recorded cursors").extend(p.next_cursor.clone()),
            Err(e) => self.error(e),
        }
        page
    }
}

/// What stands in a report where a credential was.
const REDACTED: &str = "[credential]";

/// The provider contract. Give the kit a fixture over a **fresh, empty account**.
pub async fn run_provider_kit(fx: &dyn ProviderFixture) -> Report {
    let wrong = "wrong-credential-5f2c9a7e41";
    let mut r = checks(fx, wrong).await;
    // A report is printed by a failing test and kept in CI logs. What a provider returned is
    // quoted in it, and a provider that fails the kit may be one that shows its credential:
    // the checks look at the raw values, the report holds neither credential.
    // The adapter's name is the provider's own text too (its kind).
    let secret = fx.credential();
    for s in [secret.as_str(), wrong].into_iter().filter(|s| !s.is_empty()) {
        if r.adapter.contains(s) {
            r.adapter = r.adapter.replace(s, REDACTED);
        }
        for c in &mut r.checks {
            if c.found.contains(s) {
                c.found = c.found.replace(s, REDACTED);
            }
        }
    }
    r
}

async fn checks(fx: &dyn ProviderFixture, wrong: &str) -> Report {
    let recorded = Arc::new(Recording { inner: fx.provider(), cursors: Default::default(), errors: Default::default() });
    let p: Arc<dyn ContextProvider> = recorded.clone();
    let d = p.descriptor();
    let object = fx.object();
    let mut r = Report::new("provider", d.kind);
    let kind_of = d.objects.iter().find(|o| o.name == object).cloned();
    let names: HashSet<&str> = d.objects.iter().map(|o| o.name).collect();
    r.check(
        "descriptor_is_consistent",
        "the kind is a lower-case name, object types are named once, and the fixture's object type is one of them and has a subject of its own",
        unless(
            !d.kind.is_empty()
                && d.kind.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
                && names.len() == d.objects.len()
                && !names.contains("")
                && kind_of.as_ref().is_some_and(|k| k.owns_subject),
            || format!("kind {:?}, objects {:?}, fixture object {object:?}", d.kind, d.objects),
        ),
    );
    let Some(kind_of) = kind_of else { return r };
    let mut cursors: Vec<String> = vec![];
    let mut texts: Vec<String> = vec![];

    let ids = fx.create(7).await;
    let first = drain(p.as_ref(), None, 3).await;
    r.outcome(
        "first_pull_hands_over_every_object",
        "pulling from the beginning in pages of 3 hands over each of the 7 objects, no page holds more than 3 changes, and every item has an id and facts with a facet and text each",
        first.as_ref().map_err(|e| anyhow::anyhow!("{e:#}")).map(|f| {
            let got = upserts(&f.changes, object);
            let missing: Vec<&String> = ids.iter().filter(|id| !got.contains_key(*id)).collect();
            let bad = f.changes.iter().find_map(|c| match c {
                Change::Upsert(i) => item_problem(i),
                Change::Delete(_) => None,
            });
            let empty = ids.iter().filter(|id| got.get(*id).is_some_and(|i| i.facts.is_empty())).count();
            unless(missing.is_empty() && f.largest_page <= 3 && bad.is_none() && empty == 0, || {
                format!("missing ids {missing:?}; largest page {}; {} objects without a fact; {}", f.largest_page, empty, bad.unwrap_or_default())
            })
        }),
    );
    let Ok(first) = first else { return r };
    cursors.extend(first.cursors.iter().cloned());
    let before: HashMap<String, ExternalItem> = upserts(&first.changes, object).into_iter().map(|(k, v)| (k, v.clone())).collect();

    r.outcome(
        "a_page_can_be_replayed",
        "pulling twice from the same cursor gives the same changes and the same next cursor",
        async {
            let (a, b) = (p.pull(None, 3).await.map_err(|e| anyhow::anyhow!("{e}"))?, p.pull(None, 3).await.map_err(|e| anyhow::anyhow!("{e}"))?);
            Ok(unless(a == b, || format!("first {} changes then cursor {:?}; again {} changes then cursor {:?}", a.changes.len(), a.next_cursor, b.changes.len(), b.next_cursor)))
        }
        .await,
    );

    let again = drain(p.as_ref(), first.cursor.clone(), 3).await;
    r.outcome(
        "nothing_new_after_the_cursor",
        "pulling from the last cursor while nothing changed hands over no deletion and no object in another state than before",
        again.as_ref().map_err(|e| anyhow::anyhow!("{e:#}")).map(|a| {
            let news: Vec<String> = a
                .changes
                .iter()
                .filter_map(|c| match c {
                    Change::Delete(o) => Some(format!("delete {} {}", o.object, o.id)),
                    Change::Upsert(i) if before.get(&i.object.id).is_none_or(|b| b.facts != i.facts) => Some(format!("{} {} changed", i.object.object, i.object.id)),
                    Change::Upsert(_) => None,
                })
                .collect();
            unless(news.is_empty(), || news.join("; "))
        }),
    );
    let mut cursor = again.ok().and_then(|a| {
        cursors.extend(a.cursors);
        a.cursor
    });

    // A change made before the limit: it is what the retry has to hand over. A provider that
    // answers the retry with an empty page and a cursor past the change has lost it.
    let mut before = before;
    fx.change(&ids[2]).await;
    fx.throttle(1, 7).await;
    let limited = p.pull(cursor.as_deref(), 3).await;
    let retried = drain(p.as_ref(), cursor.clone(), 3).await;
    texts.push(format!("{limited:?}"));
    let delivered =
        retried.as_ref().ok().and_then(|d| upserts(&d.changes, object).get(&ids[2]).map(|i| (*i).clone())).filter(|i| before.get(&ids[2]).is_some_and(|b| b.facts != i.facts));
    // Nothing was deleted in the account so far: a deletion among the retried changes is one
    // the provider made up, and a sync would carry it out.
    let made_up: Vec<String> = retried
        .as_ref()
        .map(|d| d.changes.iter().filter_map(|c| if let Change::Delete(o) = c { Some(format!("{} {}", o.object, o.id)) } else { None }).collect())
        .unwrap_or_default();
    r.check(
        "a_rate_limit_names_the_wait_and_loses_nothing",
        "an HTTP 429 with Retry-After: 7 is the error RateLimited with 7 seconds, which is retryable, and pulling again from the same cursor hands over the change that was waiting when the limit came, and no deletion",
        unless(
            matches!(&limited, Err(ProviderError::RateLimited { retry_after_secs: Some(7) })) && limited.as_ref().is_err_and(ProviderError::retryable) && delivered.is_some() && made_up.is_empty(),
            || {
            format!(
                "throttled pull: {limited:?}; the pulls after it: {}",
                match &retried {
                    Ok(d) => format!("{} changes, the waiting change among them: {}, deletions of objects that were not deleted: {made_up:?}", d.changes.len(), delivered.is_some()),
                    Err(e) => format!("{e:#}"),
                }
            )
        },
        ),
    );
    // What follows continues where the retry ended, as a sync would.
    if let Ok(d) = retried {
        cursors.extend(d.cursors);
        cursor = d.cursor;
    }
    if let Some(i) = delivered {
        before.insert(ids[2].clone(), i);
    }

    fx.fail(1).await;
    let failed = p.pull(cursor.as_deref(), 3).await;
    texts.push(format!("{failed:?} {}", failed.as_ref().err().map(|e| e.to_string()).unwrap_or_default()));
    r.check(
        "a_server_error_is_retryable",
        "a server error is the error Unavailable, which is retryable",
        unless(matches!(&failed, Err(ProviderError::Unavailable(_))), || format!("{failed:?}")),
    );

    fx.change(&ids[0]).await;
    let changed = drain(p.as_ref(), cursor.clone(), 3).await;
    r.outcome(
        "a_change_is_handed_over_after_its_cursor",
        "after one object changed, pulling from the last cursor hands that object over with other facts, and no other object in another state than before",
        changed.as_ref().map_err(|e| anyhow::anyhow!("{e:#}")).map(|c| {
            let got = upserts(&c.changes, object);
            let it = got.get(&ids[0]).is_some_and(|i| before.get(&ids[0]).is_some_and(|b| b.facts != i.facts));
            let others: Vec<&String> = got.iter().filter(|(id, i)| *id != &ids[0] && before.get(*id).is_none_or(|b| b.facts != i.facts)).map(|(id, _)| id).collect();
            unless(it && others.is_empty(), || format!("the changed object handed over with other facts: {it}; other objects changed: {others:?}"))
        }),
    );
    if let Ok(c) = changed {
        cursors.extend(c.cursors);
        cursor = c.cursor;
    }

    fx.delete(&ids[1]).await;
    let deleted = drain(p.as_ref(), cursor.clone(), 3).await;
    let expects = match kind_of.deletions {
        Deletions::Reported => "after one object was deleted, pulling from the last cursor reports its deletion, and no other",
        Deletions::Snapshot => "after one object was deleted, the snapshot of ids lists every other object and not the deleted one",
    };
    r.outcome(
        "a_deletion_is_learned",
        expects,
        async {
            let d = deleted.as_ref().map_err(|e| anyhow::anyhow!("{e:#}"))?;
            let reported: Vec<&ObjectRef> = d.changes.iter().filter_map(|c| if let Change::Delete(o) = c { Some(o) } else { None }).collect();
            Ok(match kind_of.deletions {
                Deletions::Reported => {
                    // The whole reference: the sync engine erases by type and id, so `company 42` is
                    // another deletion than `contact 42`.
                    let it = ObjectRef::new(object, ids[1].clone());
                    unless(reported.contains(&&it) && reported.iter().all(|o| **o == it), || format!("deletions reported: {reported:?}"))
                }
                Deletions::Snapshot => {
                    let listed = snapshot_ids(p.as_ref(), object).await?;
                    let missing: Vec<&String> = ids.iter().filter(|id| *id != &ids[1] && !listed.contains(*id)).collect();
                    unless(!listed.contains(&ids[1]) && missing.is_empty(), || format!("the deleted id is listed: {}; ids not listed: {missing:?}", listed.contains(&ids[1])))
                }
            })
        }
        .await,
    );
    if let Ok(d) = deleted {
        cursors.extend(d.cursors);
    }

    let foreign = p.pull(Some("not-a-cursor-of-this-provider"), 3).await;
    texts.push(format!("{:?}", foreign.as_ref().err()));
    r.check(
        "a_foreign_cursor_is_refused",
        "a cursor the provider did not give is the error Invalid, not a pull from somewhere",
        unless(matches!(&foreign, Err(ProviderError::Invalid(_))), || match &foreign {
            Ok(page) => format!("a page of {} changes", page.changes.len()),
            Err(e) => format!("{e:?}"),
        }),
    );

    let refused = fx.provider_with(wrong).pull(None, 3).await;
    let shown = format!("{refused:?} {}", refused.as_ref().err().map(|e| e.to_string()).unwrap_or_default());
    r.check(
        "a_refused_credential_is_final_and_not_shown",
        "a credential the system refuses is the error Unauthorized, which is not retryable, and neither its text nor its debug form shows the credential, even when the system echoes it",
        unless(matches!(&refused, Err(ProviderError::Unauthorized(_))) && !shown.contains(wrong), || if shown.contains(wrong) { "the error shows the credential".to_string() } else { format!("{refused:?}") }),
    );

    let secret = fx.credential();
    // Everything the provider returned to any call above, not only what the checks kept.
    cursors.extend(recorded.cursors.lock().expect("the recorded cursors").iter().cloned());
    texts.extend(recorded.errors.lock().expect("the recorded errors").iter().cloned());
    let leaks: Vec<&str> =
        [("a cursor", cursors.iter().any(|c| c.contains(&secret))), ("an error", texts.iter().any(|t| t.contains(&secret))), ("its kind", d.kind.contains(&secret))]
            .into_iter()
            .filter(|(_, l)| *l)
            .map(|(w, _)| w)
            .collect();
    r.check(
        "the_credential_is_in_no_cursor_and_no_error",
        "no cursor and no error the provider returned to any pull or snapshot holds the credential, and neither does its kind",
        unless(secret.len() >= 8 && leaks.is_empty(), || {
            if secret.len() < 8 {
                "the fixture's credential is shorter than 8 characters: too short to look for".to_string()
            } else {
                format!("found in {}", leaks.join(" and "))
            }
        }),
    );
    r
}

#[cfg(test)]
mod tests {
    //! The kit on a provider that keeps its account in memory, and on the same provider with
    //! one fault at a time: each fault is one the kit has to name.
    use super::*;
    use std::sync::Mutex;

    const VALID: &str = "valid-credential-0a1b2c3d4e";

    #[derive(Clone, Copy, PartialEq)]
    enum Fault {
        None,
        /// The pull after a rate limit answers with an empty last page.
        SkipsAfterLimit,
        /// A server error comes as the wrong variant, with the credential in its text.
        ShowsCredentialInServerError,
        /// A deletion is also reported for an object of another type with the same id.
        DeletesAnotherType,
        /// The pull after a rate limit also reports the deletion of an object that exists.
        DeletesOnRetry,
        /// A page pulled from the beginning a second time has the credential in its cursor.
        ShowsCredentialOnReplay,
        /// The kind is the credential.
        KindIsCredential,
    }

    #[derive(Default)]
    struct Account {
        /// Every change in order; a cursor is a position in it.
        log: Vec<Change>,
        versions: HashMap<String, usize>,
        throttle: (usize, u64),
        fail: usize,
        /// The pull under way is the first after a rate limit.
        after_limit: bool,
        /// Pulls from the beginning so far.
        from_start: usize,
    }

    fn item(id: &str, version: usize) -> Change {
        Change::Upsert(ExternalItem {
            object: ObjectRef::new("contact", id),
            owner: None,
            updated_at: None,
            facts: vec![ExternalFact::semantic("name", format!("Contact {id}, version {version}."))],
            partial: false,
        })
    }

    struct Fake {
        account: Arc<Mutex<Account>>,
        credential: String,
        fault: Fault,
    }

    #[async_trait]
    impl ContextProvider for Fake {
        fn descriptor(&self) -> Descriptor {
            let object = |name| ObjectType { name, owns_subject: true, deletions: Deletions::Reported };
            Descriptor { kind: if self.fault == Fault::KindIsCredential { VALID } else { "fake" }, objects: vec![object("contact"), object("company")], default_base_url: None }
        }

        async fn pull(&self, cursor: Option<&str>, limit: usize) -> Result<Page, ProviderError> {
            let mut a = self.account.lock().unwrap();
            if a.fail > 0 {
                a.fail -= 1;
                return Err(match self.fault {
                    Fault::ShowsCredentialInServerError => ProviderError::Invalid(format!("HTTP 503 for the token {}", self.credential)),
                    _ => ProviderError::Unavailable("HTTP 503".into()),
                });
            }
            if a.throttle.0 > 0 {
                a.throttle.0 -= 1;
                a.after_limit = true;
                return Err(ProviderError::RateLimited { retry_after_secs: Some(a.throttle.1) });
            }
            if self.credential != VALID {
                return Err(ProviderError::Unauthorized("the token was refused".into()));
            }
            let from = match cursor {
                None => 0,
                Some(c) => c
                    .strip_prefix("at:")
                    .and_then(|n| n.split(':').next()?.parse::<usize>().ok())
                    .filter(|n| *n <= a.log.len())
                    .ok_or_else(|| ProviderError::Invalid("not a cursor of this provider".into()))?,
            };
            let after_limit = std::mem::take(&mut a.after_limit);
            if after_limit && self.fault == Fault::SkipsAfterLimit {
                return Ok(Page { changes: vec![], next_cursor: format!("at:{}", a.log.len()), done: true });
            }
            if cursor.is_none() {
                a.from_start += 1;
            }
            let mut changes: Vec<Change> = a.log.iter().skip(from).take(limit).cloned().collect();
            let next = from + changes.len();
            if after_limit && self.fault == Fault::DeletesOnRetry {
                changes.push(Change::Delete(ObjectRef::new("contact", "6")));
            }
            let shown = if cursor.is_none() && a.from_start > 1 && self.fault == Fault::ShowsCredentialOnReplay { format!(":{VALID}") } else { String::new() };
            Ok(Page { changes, next_cursor: format!("at:{next}{shown}"), done: next == a.log.len() })
        }
    }

    struct Fixture {
        account: Arc<Mutex<Account>>,
        fault: Fault,
    }

    #[async_trait]
    impl ProviderFixture for Fixture {
        fn provider(&self) -> Arc<dyn ContextProvider> {
            self.provider_with(VALID)
        }
        fn provider_with(&self, credential: &str) -> Arc<dyn ContextProvider> {
            Arc::new(Fake { account: self.account.clone(), credential: credential.into(), fault: self.fault })
        }
        fn credential(&self) -> String {
            VALID.into()
        }
        fn object(&self) -> &'static str {
            "contact"
        }
        async fn create(&self, n: usize) -> Vec<String> {
            let mut a = self.account.lock().unwrap();
            (0..n)
                .map(|_| {
                    let id = (a.versions.len() + 1).to_string();
                    a.versions.insert(id.clone(), 1);
                    a.log.push(item(&id, 1));
                    id
                })
                .collect()
        }
        async fn change(&self, id: &str) {
            let mut a = self.account.lock().unwrap();
            let v = a.versions.get_mut(id).expect("the object exists");
            *v += 1;
            let change = item(id, *v);
            a.log.push(change);
        }
        async fn delete(&self, id: &str) {
            let mut a = self.account.lock().unwrap();
            a.log.push(Change::Delete(ObjectRef::new("contact", id)));
            if self.fault == Fault::DeletesAnotherType {
                a.log.push(Change::Delete(ObjectRef::new("company", id)));
            }
        }
        async fn throttle(&self, requests: usize, retry_after_secs: u64) {
            self.account.lock().unwrap().throttle = (requests, retry_after_secs);
        }
        async fn fail(&self, requests: usize) {
            self.account.lock().unwrap().fail = requests;
        }
    }

    async fn kit(fault: Fault) -> Report {
        run_provider_kit(&Fixture { account: Arc::default(), fault }).await
    }

    fn failed(r: &Report) -> Vec<&str> {
        r.failures().iter().map(|c| c.name.as_str()).collect()
    }

    #[tokio::test]
    async fn a_provider_that_keeps_the_contract_passes_every_check() {
        let r = kit(Fault::None).await;
        r.assert_passed();
        assert_eq!(r.checks.len(), 11);
    }

    #[tokio::test]
    async fn a_retry_that_skips_a_waiting_change_is_caught() {
        let r = kit(Fault::SkipsAfterLimit).await;
        assert!(failed(&r).contains(&"a_rate_limit_names_the_wait_and_loses_nothing"), "{}", r.failure_text());
    }

    #[tokio::test]
    async fn a_deletion_of_another_type_with_the_same_id_is_caught() {
        let r = kit(Fault::DeletesAnotherType).await;
        assert_eq!(failed(&r), ["a_deletion_is_learned"], "{}", r.failure_text());
    }

    #[tokio::test]
    async fn a_credential_a_provider_shows_is_caught_and_is_not_in_the_report() {
        let r = kit(Fault::ShowsCredentialInServerError).await;
        let names = failed(&r);
        assert!(names.contains(&"a_server_error_is_retryable") && names.contains(&"the_credential_is_in_no_cursor_and_no_error"), "{names:?}");
        let printed = format!("{} {}", r.failure_text(), serde_json::to_string(&r).unwrap());
        assert!(!printed.contains(VALID) && printed.contains(REDACTED), "{printed}");
    }

    #[tokio::test]
    async fn a_deletion_made_up_on_the_retry_is_caught() {
        let r = kit(Fault::DeletesOnRetry).await;
        assert_eq!(failed(&r), ["a_rate_limit_names_the_wait_and_loses_nothing"], "{}", r.failure_text());
    }

    #[tokio::test]
    async fn a_credential_shown_only_when_a_page_is_replayed_is_caught() {
        let r = kit(Fault::ShowsCredentialOnReplay).await;
        assert_eq!(failed(&r), ["the_credential_is_in_no_cursor_and_no_error"], "{}", r.failure_text());
        assert!(!serde_json::to_string(&r).unwrap().contains(VALID));
    }

    #[tokio::test]
    async fn a_credential_given_as_the_kind_is_caught_and_is_not_in_the_report() {
        let r = kit(Fault::KindIsCredential).await;
        assert!(failed(&r).contains(&"the_credential_is_in_no_cursor_and_no_error"), "{}", r.failure_text());
        let printed = format!("{} {} {}", r.failure_text(), r.summary(), serde_json::to_string(&r).unwrap());
        assert!(!printed.contains(VALID) && r.adapter == REDACTED, "{printed}");
    }
}
