//! Fork-only behavior pin for the cook-level wait bound (work#1589
//! fold 3). A `just vendor import` from a wrong fork state rewrites
//! `vendor/PINS.toml` cleanly and would silently drop the feature; this
//! pin keeps it observable.
//!
//! The bound is ONE clock per cook: it starts at the cook's first CAS
//! attempt and survives every takeover. Before the fix each wait window
//! minted its own clock inside `wait_for_mint`, so a chain of dead
//! winners (takeover, CAS loss to the next winner, next dead winner, …)
//! extended a waiter's total wait past [`cook_lock::WAIT_BOUND`] by one
//! bound per window.
//!
//! The pin drives the REAL serialized cook against a scripted fake
//! daemon on tokio's paused clock, so the wiring — which instant feeds
//! the bound — is what is under test, not a helper the test itself
//! calls.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use sandbox_driver::{
    Capabilities, Error, Exec, Filesystem, PlatformInfo, ProviderKind, Sandbox, SandboxId,
    SandboxProvider, SandboxSpec, SandboxState, SandboxStatus,
};

use crate::cook_lock::{self, LOCK_HOLDER_LABEL, LOCK_ROLE_VALUE, LOCK_TAG_LABEL};
use crate::image_build::{EnvironmentBuild, ROLE_LABEL, ROLE_VALUE, ensure_environment_image};

/// What one observation of the lock container reports.
#[derive(Clone, Debug, PartialEq, Eq)]
struct LockState {
    id:      String,
    holder:  String,
    running: bool,
}

/// The scripted daemon's state, shared by the provider and every
/// container it hands out.
struct DaemonState {
    /// The lock container for [`TAG`]: `None` while nobody holds the
    /// build right.
    lock:          Mutex<Option<LockState>>,
    /// Installed the moment a lock is deleted — the competitor that
    /// wins the CAS right after this cook reclaimed a corpse.
    competitor:    Mutex<Option<LockState>>,
    /// Every holder the daemon carries, alive or already deleted. The
    /// two scripted winners' holders ride in from the start: the cook
    /// creates its holder BEFORE its lock, so the waiter's liveness
    /// lookup must find exactly the winner the lock names.
    holders:       Mutex<Vec<(String, bool)>>,
    /// How many lock creates the daemon accepted (the CAS wins).
    cas_wins:      AtomicUsize,
    /// How many lock containers were deleted.
    locks_deleted: AtomicUsize,
    /// The holder's one-shot facet: the daemon's image set, as the
    /// cook probes it.
    probe:         Probe,
}

impl DaemonState {
    /// A reclaim: the lock container goes, and the competitor installs
    /// its own lock in the same instant — the takeover's CAS loss is
    /// scripted, not raced.
    fn reclaim(&self) {
        let competitor = self.competitor.lock().unwrap().clone();
        *self.lock.lock().unwrap() = competitor;
        self.locks_deleted.fetch_add(1, Ordering::SeqCst);
    }

    fn winner_never_mints() -> Arc<Self> {
        Arc::new(Self {
            lock:          Mutex::new(Some(LockState {
                id:      "corpse".to_owned(),
                holder:  "petri-env-cook-dead-winner".to_owned(),
                running: false,
            })),
            competitor:    Mutex::new(Some(LockState {
                id:      "live".to_owned(),
                holder:  "petri-env-cook-live-winner".to_owned(),
                running: true,
            })),
            holders:       Mutex::new(vec![
                ("petri-env-cook-dead-winner".to_owned(), false),
                ("petri-env-cook-live-winner".to_owned(), true),
            ]),
            cas_wins:      AtomicUsize::new(0),
            locks_deleted: AtomicUsize::new(0),
            probe:         Probe {
                probes: AtomicUsize::new(0),
            },
        })
    }
}

/// The daemon-side CAS and the label-keyed listings the waiter observes.
struct FakeDaemon(Arc<DaemonState>);

#[async_trait]
impl SandboxProvider for FakeDaemon {
    fn kind(&self) -> &ProviderKind {
        unreachable!("the cook never asks the provider for its kind")
    }

    fn capabilities(&self) -> &Capabilities {
        unreachable!("the cook never asks the provider for capabilities")
    }

    async fn create(
        &self,
        spec: &SandboxSpec,
        _events: Option<sandbox_driver::EventContext>,
    ) -> sandbox_driver::Result<Arc<dyn Sandbox>> {
        let name = spec
            .name
            .clone()
            .expect("the cook names every container it creates");
        match spec.labels.get(ROLE_LABEL).map(String::as_str) {
            // The CAS: one atomic create under the fixed lock name.
            Some(LOCK_ROLE_VALUE) => {
                let tag = spec
                    .labels
                    .get(LOCK_TAG_LABEL)
                    .expect("the lock names its tag on a label");
                assert_eq!(
                    name,
                    cook_lock::lock_name(tag),
                    "the lock is the fixed per-tag name"
                );
                let mut lock = self.0.lock.lock().unwrap();
                if let Some(held) = lock.as_ref() {
                    // The daemon's refusal — `cook_lock::is_name_conflict`.
                    return Err(Error::invalid_spec(
                        "name",
                        format!("a container with this name already exists ({})", held.id),
                    ));
                }
                *lock = Some(LockState {
                    id:      format!("lock-{}", self.0.cas_wins.load(Ordering::SeqCst) + 1),
                    holder:  spec
                        .labels
                        .get(LOCK_HOLDER_LABEL)
                        .expect("the winner's holder rides the lock's labels")
                        .clone(),
                    running: true,
                });
                self.0.cas_wins.fetch_add(1, Ordering::SeqCst);
                Ok(Arc::new(FakeContainer {
                    state: self.0.clone(),
                    role: Role::Lock,
                    name,
                }))
            }
            // The cook's holder: the one-shot carrier.
            Some(ROLE_VALUE) => {
                self.0.holders.lock().unwrap().push((name.clone(), true));
                Ok(Arc::new(FakeContainer {
                    state: self.0.clone(),
                    role: Role::Holder,
                    name,
                }))
            }
            other => unreachable!("the cook creates only a holder or a lock, got {other:?}"),
        }
    }

    async fn attach(
        &self,
        _id: &SandboxId,
        _events: Option<sandbox_driver::EventContext>,
    ) -> sandbox_driver::Result<Arc<dyn Sandbox>> {
        unreachable!("the cook attaches to nothing")
    }

    /// The waiter's reclaim deletes a stale lock by id (the driver's
    /// own delete door).
    async fn delete(
        &self,
        id: &SandboxId,
        _events: Option<sandbox_driver::EventContext>,
    ) -> sandbox_driver::Result<()> {
        assert_eq!(
            self.0
                .lock
                .lock()
                .unwrap()
                .as_ref()
                .map(|lock| lock.id.as_str()),
            Some(id.as_str()),
            "the reclaim names the corpse it observed"
        );
        self.0.reclaim();
        Ok(())
    }

    async fn list(
        &self,
        filter: &sandbox_driver::SandboxFilter,
    ) -> sandbox_driver::Result<Vec<SandboxStatus>> {
        match filter.labels.get(ROLE_LABEL).map(String::as_str) {
            // The waiter's lock observation.
            Some(LOCK_ROLE_VALUE) => {
                let tag = filter
                    .labels
                    .get(LOCK_TAG_LABEL)
                    .expect("the waiter observes the lock by its tag");
                let lock = self.0.lock.lock().unwrap();
                Ok(lock
                    .iter()
                    .map(|lock| {
                        let mut status = SandboxStatus::new(
                            SandboxId::try_new(lock.id.as_str()).expect("the lock id is valid"),
                            if lock.running {
                                SandboxState::Running
                            } else {
                                SandboxState::Stopped
                            },
                        );
                        status.name = Some(cook_lock::lock_name(tag));
                        status
                            .labels
                            .insert(LOCK_HOLDER_LABEL.to_owned(), lock.holder.clone());
                        status
                    })
                    .collect())
            }
            // The winner's holder liveness lookup.
            Some(ROLE_VALUE) => Ok(self
                .0
                .holders
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, alive)| *alive)
                .map(|(name, _)| {
                    let mut status = SandboxStatus::new(
                        SandboxId::try_new(name.as_str()).expect("the holder name is a valid id"),
                        SandboxState::Running,
                    );
                    status.name = Some(name.clone());
                    status
                })
                .collect()),
            other => unreachable!("the cook lists only locks or holders, got {other:?}"),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Holder,
    Lock,
}

struct FakeContainer {
    state: Arc<DaemonState>,
    role:  Role,
    name:  String,
}

#[async_trait]
impl Sandbox for FakeContainer {
    fn id(&self) -> &SandboxId {
        unreachable!("the cook never asks a container for its id")
    }

    fn capabilities(&self) -> &Capabilities {
        unreachable!("the cook checks the one-shot facet itself")
    }

    async fn describe(&self) -> sandbox_driver::Result<SandboxStatus> {
        unreachable!("the cook never describes its machinery")
    }

    fn working_directory(&self) -> &str {
        crate::CONTAINER_WORKSPACE
    }

    async fn platform_info(&self) -> sandbox_driver::Result<PlatformInfo> {
        unreachable!("the cook never probes the platform")
    }

    async fn start(&self) -> sandbox_driver::Result<()> {
        unreachable!("a created container runs")
    }

    async fn stop(&self) -> sandbox_driver::Result<()> {
        Ok(())
    }

    async fn delete(&self) -> sandbox_driver::Result<()> {
        match self.role {
            Role::Lock => {
                self.state.reclaim();
                Ok(())
            }
            Role::Holder => {
                for (name, alive) in self.state.holders.lock().unwrap().iter_mut() {
                    if *name == self.name {
                        *alive = false;
                    }
                }
                Ok(())
            }
        }
    }

    async fn fork(
        &self,
        _options: &sandbox_driver::ForkOptions,
    ) -> sandbox_driver::Result<Arc<dyn Sandbox>> {
        unreachable!("the cook forks nothing")
    }

    async fn resize(&self, _resources: &sandbox_driver::Resources) -> sandbox_driver::Result<()> {
        unreachable!("the cook resizes nothing")
    }

    async fn snapshot(
        &self,
        _options: &sandbox_driver::SandboxSnapshotOptions,
    ) -> sandbox_driver::Result<sandbox_driver::SnapshotId> {
        unreachable!("the cook snapshots nothing")
    }

    async fn recover(&self) -> sandbox_driver::Result<()> {
        unreachable!("the cook recovers nothing")
    }

    async fn refresh_activity(&self) -> sandbox_driver::Result<()> {
        unreachable!("the cook refreshes nothing")
    }

    async fn set_timers(
        &self,
        _timers: &sandbox_driver::LifecycleTimers,
    ) -> sandbox_driver::Result<()> {
        unreachable!("the cook sets no timers")
    }

    async fn set_labels(&self, _labels: &BTreeMap<String, String>) -> sandbox_driver::Result<()> {
        unreachable!("the cook relabels nothing")
    }

    async fn update_network(
        &self,
        _policy: &sandbox_driver::NetworkPolicy,
    ) -> sandbox_driver::Result<()> {
        unreachable!("the cook reconfigures no network")
    }

    fn exec(&self) -> &dyn Exec {
        unreachable!("a parked cook runs no step")
    }

    fn fs(&self) -> &dyn Filesystem {
        unreachable!("a parked cook reads no file through the container")
    }

    fn one_shot(&self) -> Option<&dyn sandbox_driver::OneShot> {
        match self.role {
            Role::Holder => Some(&self.state.probe),
            Role::Lock => None,
        }
    }
}

/// The daemon's image set, as the cook's holder probes it: the tag
/// never mints, and no cooked image exists to prepare a recipe in.
struct Probe {
    probes: AtomicUsize,
}

#[async_trait]
impl sandbox_driver::OneShot for Probe {
    async fn run(
        &self,
        _spec: &sandbox_driver::OneShotSpec,
        _controls: sandbox_driver::ExecControls,
    ) -> sandbox_driver::Result<sandbox_driver::ExecStreamingResult> {
        panic!("a parked cook builds nothing")
    }

    async fn image_present(&self, _reference: &str) -> sandbox_driver::Result<bool> {
        self.probes.fetch_add(1, Ordering::SeqCst);
        Ok(false)
    }

    async fn newest_image(&self, _prefix: &str) -> sandbox_driver::Result<Option<String>> {
        // No cooked image on the daemon: the cook falls back to the
        // whole-tree digest and never uploads a mini-context.
        Ok(None)
    }
}

/// A throwaway git checkout: the whole-tree digest fallback refuses a
/// non-checkout.
fn context_fixture(label: &str) -> PathBuf {
    let root =
        std::env::temp_dir().join(format!("petri-cook-clock-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join(".git")).expect("create the fixture checkout");
    std::fs::write(root.join("Dockerfile"), "FROM busybox").expect("write the fixture file");
    root
}

/// THE CLOCK PIN (work#1589 fold 3): the wait bound is COOK-LEVEL. A
/// cook that takes over a dead winner's lock, loses the re-acquire to
/// the next winner, and then waits on a winner that never mints parks
/// exactly [`cook_lock::WAIT_BOUND`] after ITS OWN first CAS attempt —
/// not one bound after the second window opened.
///
/// RED against the per-window clock (the tree before fold 3): window 1
/// opens at 0s, the corpse reads stale at 0s, the grace
/// ([`cook_lock::LOCK_RECLAIM_GRACE`] = 30s) is past at the 40s poll,
/// the takeover's CAS loses, and window 2 opens at 40s; a window-local
/// clock parks at 40s + 3600s, and this assertion reads `3640s` — the
/// cook outlived its bound by the whole first window.
#[tokio::test(start_paused = true)]
async fn the_wait_bound_is_one_clock_across_takeover_windows() {
    let state = DaemonState::winner_never_mints();
    let provider: Arc<dyn SandboxProvider> = Arc::new(FakeDaemon(state.clone()));
    let context = context_fixture("takeover");

    let cook_started = tokio::time::Instant::now();
    let cooked = ensure_environment_image(&provider, &EnvironmentBuild {
        dockerfile: "FROM busybox".to_owned(),
        context:    context.display().to_string(),
    })
    .await;

    // The interleaving really ran: one reclaim, one lost re-acquire,
    // and no build right ever held by this cook.
    assert_eq!(
        state.locks_deleted.load(Ordering::SeqCst),
        1,
        "the cook took the corpse over once"
    );
    assert_eq!(
        state.cas_wins.load(Ordering::SeqCst),
        0,
        "the cook never won the CAS"
    );
    let holders = state.holders.lock().unwrap();
    assert_eq!(
        holders.len(),
        3,
        "the cook created exactly one holder of its own"
    );
    assert!(
        !holders[2].1,
        "a parked cook reaps the holder it created (the two scripted winners' \
         holders are the daemon's, not the cook's)"
    );
    assert!(
        holders[1].1,
        "the live winner's holder still runs: the cook took nothing live over"
    );
    drop(holders);

    let error = cooked.expect_err("a cook whose winner never mints parks");
    let message = error.to_string();
    assert!(
        message.contains("waited 3600s"),
        "the park error reports the cook-level total: {message}"
    );
    assert_eq!(
        cook_started.elapsed(),
        cook_lock::WAIT_BOUND,
        "the bound bounds the WHOLE cook's waiting — takeovers included"
    );
}

/// The control for the pin above: on ONE window — no takeover, a live
/// winner that never mints — both clocks agree, so the park lands on
/// the same instant. A tree that lost the bound entirely parks never
/// and this test hangs; one that merely shortened it parks early here.
#[tokio::test(start_paused = true)]
async fn a_single_window_parks_on_the_bound() {
    let state = DaemonState::winner_never_mints();
    {
        let mut lock = state.lock.lock().unwrap();
        let live = state.competitor.lock().unwrap().clone();
        *lock = live;
        *state.competitor.lock().unwrap() = None;
    }
    let provider: Arc<dyn SandboxProvider> = Arc::new(FakeDaemon(state.clone()));
    let context = context_fixture("single-window");

    let cook_started = tokio::time::Instant::now();
    let cooked = ensure_environment_image(&provider, &EnvironmentBuild {
        dockerfile: "FROM busybox".to_owned(),
        context:    context.display().to_string(),
    })
    .await;

    assert_eq!(
        state.locks_deleted.load(Ordering::SeqCst),
        0,
        "a live winner is never reclaimed"
    );
    assert!(cooked.is_err(), "the cook parks: {cooked:?}");
    assert_eq!(cook_started.elapsed(), cook_lock::WAIT_BOUND);
    assert!(
        state.probe.probes.load(Ordering::SeqCst) >= 2,
        "the cook probed the daemon for the mint before parking"
    );
}
