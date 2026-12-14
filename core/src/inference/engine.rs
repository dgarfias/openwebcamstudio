//! The lazily-loaded model session the effects run on. A provider swap builds
//! a whole new [`Engine`] off the frame path and replaces the old one.

use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use tracing::warn;

use super::models::SelfieSeg;

/// A lazily-loaded model, with a failure memo so a missing model is logged
/// once, and a last-use stamp so an idle one can be dropped.
struct Slot<T> {
    model: Option<T>,
    active_ep: Option<&'static str>,
    failed: bool,
    /// Queued for, or being loaded by, a background loader.
    loading: bool,
    used: Instant,
}

impl<T> Default for Slot<T> {
    fn default() -> Self {
        Self {
            model: None,
            active_ep: None,
            failed: false,
            loading: false,
            used: Instant::now(),
        }
    }
}

/// What a model accessor did with an empty slot.
#[derive(PartialEq)]
enum Touch {
    Nothing,
    Loaded,
    Queued,
}

impl<T> Slot<T> {
    /// Load an empty slot now, or in background mode queue it and return.
    fn touch(
        &mut self,
        background: bool,
        provider: &str,
        load: impl FnOnce(&str) -> anyhow::Result<(T, &'static str, Option<String>)>,
        unavailable: &str,
        fallback_out: &mut Option<String>,
    ) -> Touch {
        if self.model.is_some() || self.failed || self.loading {
            return Touch::Nothing;
        }
        if background {
            self.loading = true;
            return Touch::Queued;
        }
        self.ensure_loaded(provider, load, unavailable, fallback_out);
        Touch::Loaded
    }

    /// Take a background load's result into a slot still waiting for it.
    fn adopt(&mut self, from: Slot<T>) -> bool {
        if !self.loading {
            return false;
        }
        self.model = from.model;
        self.active_ep = from.active_ep;
        self.failed = from.failed;
        self.loading = false;
        self.used = Instant::now();
        true
    }

    fn ensure_loaded(
        &mut self,
        provider: &str,
        load: impl FnOnce(&str) -> anyhow::Result<(T, &'static str, Option<String>)>,
        unavailable: &str,
        fallback_out: &mut Option<String>,
    ) {
        if self.model.is_none() && !self.failed {
            match load(provider) {
                Ok((m, ep, fallback)) => {
                    self.model = Some(m);
                    self.active_ep = Some(ep);
                    if let Some(fb) = fallback {
                        *fallback_out = Some(fb);
                    }
                }
                Err(err) => {
                    warn!(%err, "{unavailable}");
                    self.failed = true;
                }
            }
        }
    }

    fn as_mut(&mut self) -> Option<&mut T> {
        self.used = Instant::now();
        self.model.as_mut()
    }

    #[cfg(test)]
    fn get_simple(
        &mut self,
        load: impl FnOnce() -> anyhow::Result<T>,
        unavailable: &str,
    ) -> Option<&mut T> {
        let mut fb = None;
        self.ensure_loaded(
            "cpu",
            |_| load().map(|m| (m, "cpu", None)),
            unavailable,
            &mut fb,
        );
        self.as_mut()
    }

    fn is_loaded(&self) -> bool {
        self.model.is_some()
    }

    fn preloaded(loaded: Option<(T, &'static str)>) -> Self {
        let mut slot = Self::default();
        if let Some((model, ep)) = loaded {
            slot.model = Some(model);
            slot.active_ep = Some(ep);
        }
        slot
    }

    fn unload_idle(&mut self, max_idle: Duration) -> bool {
        if self.model.is_some() && self.used.elapsed() >= max_idle {
            self.model = None;
            self.active_ep = None;
            return true;
        }
        false
    }
}

/// Which models an [`Engine`] has loaded or should warm up.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LoadedModels {
    pub selfie: bool,
}

impl LoadedModels {
    pub fn any(&self) -> bool {
        self.selfie
    }
}

/// Background loads still running; exiting under one crashes inside onnxruntime.
static IN_FLIGHT: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

struct InFlight;

impl InFlight {
    fn start() -> Self {
        *IN_FLIGHT.0.lock().unwrap() += 1;
        InFlight
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        *IN_FLIGHT.0.lock().unwrap() -= 1;
        IN_FLIGHT.1.notify_all();
    }
}

/// Block until no background load is running, or `timeout`; true if none is.
pub fn wait_for_loads(timeout: Duration) -> bool {
    let guard = IN_FLIGHT.0.lock().unwrap();
    let (count, _) = IN_FLIGHT
        .1
        .wait_timeout_while(guard, timeout, |n| *n > 0)
        .unwrap();
    *count == 0
}

/// Models the frame path asked for in background mode, to load off its thread.
#[derive(Debug)]
pub struct LoadRequest {
    pub provider: String,
    pub generation: u64,
    pub models: LoadedModels,
}

impl LoadRequest {
    /// Compile the requested models on a worker thread, then hand to [`Engine::adopt`].
    pub fn run(self) -> Loaded {
        let _in_flight = InFlight::start();
        let mut engine = Engine::with_provider(&self.provider);
        if self.models.selfie {
            let _ = engine.selfie();
        }
        engine.prime();
        Loaded {
            generation: self.generation,
            engine,
        }
    }
}

/// A background load's result, for the engine generation that asked for it.
pub struct Loaded {
    generation: u64,
    engine: Engine,
}

/// Compile `models` on `provider` and drop them so OpenVINO's compile cache is ready.
pub fn warm(provider: &str, models: LoadedModels) -> (&'static str, Option<String>) {
    let loaded = LoadRequest {
        provider: provider.to_owned(),
        generation: 0,
        models,
    }
    .run();
    (loaded.engine.active, loaded.engine.detail)
}

pub struct Engine {
    pub generation: u64,
    pub provider: String,
    pub active: &'static str,
    pub detail: Option<String>,
    pub background: bool,
    queued: LoadedModels,
    selfie: Slot<SelfieSeg>,
}

impl Default for Engine {
    fn default() -> Self {
        Self::with_provider(&super::requested_ep())
    }
}

impl Engine {
    fn with_provider(provider: &str) -> Self {
        let mut eng = Self {
            generation: 0,
            provider: provider.to_owned(),
            active: "cpu",
            detail: None,
            background: false,
            queued: LoadedModels::default(),
            selfie: Slot::default(),
        };
        eng.update_active_status();
        eng
    }

    pub fn degraded(&self) -> bool {
        super::degraded(&self.provider, self.active)
    }

    pub fn take_request(&mut self) -> Option<LoadRequest> {
        let models = std::mem::take(&mut self.queued);
        models.any().then(|| LoadRequest {
            provider: self.provider.clone(),
            generation: self.generation,
            models,
        })
    }

    pub fn adopt(&mut self, loaded: Loaded) -> bool {
        if loaded.generation != self.generation {
            return false;
        }
        let from = loaded.engine;
        let any = self.selfie.adopt(from.selfie);
        if any {
            if from.detail.is_some() {
                self.detail = from.detail;
            }
            self.update_active_status();
        }
        any
    }

    pub fn load(provider: &str, wanted: LoadedModels) -> anyhow::Result<Self> {
        super::reset_accel_failed();
        let mut detail = None;
        let selfie = reload(
            wanted.selfie,
            SelfieSeg::load_with_provider,
            provider,
            &mut detail,
        )?;

        let mut eng = Self {
            generation: 0,
            provider: provider.to_string(),
            active: "cpu",
            detail,
            background: false,
            queued: LoadedModels::default(),
            selfie: Slot::preloaded(selfie),
        };
        eng.update_active_status();
        eng.prime();
        Ok(eng)
    }

    fn prime(&mut self) {
        const S: usize = 64;
        let blank = vec![0u8; S * S * 4];
        if let Some(m) = self.selfie.model.as_mut() {
            let _ = m.segment(&blank, S, S, S * 4);
        }
    }

    pub fn loaded(&self) -> LoadedModels {
        LoadedModels {
            selfie: self.selfie.is_loaded(),
        }
    }

    pub fn replace(&mut self, next: Engine) {
        let generation = self.generation + 1;
        let background = self.background;
        *self = next;
        self.generation = generation;
        self.background = background;
        super::reset_accel_failed();
    }

    pub fn update_active_status(&mut self) {
        match self.selfie.active_ep {
            None => {
                let (active, detail) = super::predicted_active(&self.provider);
                self.detail = detail;
                self.active = active;
            }
            Some(ep) => self.active = ep,
        }
    }

    pub fn selfie_failed(&self) -> bool {
        self.selfie.failed
    }

    pub fn selfie(&mut self) -> Option<&mut SelfieSeg> {
        let mut fb = None;
        match self.selfie.touch(
            self.background,
            &self.provider,
            SelfieSeg::load_with_provider,
            "selfie segmentation unavailable; portrait blur / bg replace disabled",
            &mut fb,
        ) {
            Touch::Nothing => {}
            Touch::Queued => self.queued.selfie = true,
            Touch::Loaded => {
                if fb.is_some() {
                    self.detail = fb;
                }
                self.update_active_status();
            }
        }
        self.selfie.as_mut()
    }

    pub fn unload_idle(&mut self, max_idle: Duration) -> bool {
        let freed = self.selfie.unload_idle(max_idle);
        if freed {
            self.update_active_status();
        }
        freed
    }

    #[cfg(test)]
    pub(crate) fn offline() -> Self {
        let mut eng = Self::default();
        eng.selfie.failed = true;
        eng
    }
}

fn reload<T>(
    wanted: bool,
    load: impl FnOnce(&str) -> anyhow::Result<(T, &'static str, Option<String>)>,
    provider: &str,
    detail: &mut Option<String>,
) -> anyhow::Result<Option<(T, &'static str)>> {
    if !wanted {
        return Ok(None);
    }
    let (model, ep, fallback) = load(provider)?;
    if fallback.is_some() {
        *detail = fallback;
    }
    Ok(Some((model, ep)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_slot_unloads_then_reloads_on_demand() {
        let mut slot: Slot<u32> = Slot::default();
        assert_eq!(slot.get_simple(|| Ok(7), "x"), Some(&mut 7));
        assert!(!slot.unload_idle(Duration::from_secs(60)));
        assert!(slot.unload_idle(Duration::ZERO));
        assert!(!slot.unload_idle(Duration::ZERO));
        assert_eq!(slot.get_simple(|| Ok(8), "x"), Some(&mut 8));
    }

    #[test]
    fn failed_slot_is_not_retried() {
        let mut slot: Slot<u32> = Slot::default();
        assert!(slot.get_simple(|| anyhow::bail!("missing"), "x").is_none());
        assert!(slot.get_simple(|| Ok(1), "x").is_none());
    }

    #[test]
    fn background_mode_queues_loads_once_and_adopts_them() {
        let mut eng = Engine::with_provider("cpu");
        eng.background = true;
        assert!(eng.selfie().is_none());
        assert!(eng.selfie().is_none());
        let req = eng.take_request().expect("queued");
        assert_eq!(req.models, LoadedModels { selfie: true });
        assert!(eng.take_request().is_none());
        assert!(eng.selfie().is_none());
        assert!(eng.take_request().is_none());

        assert!(eng.adopt(req.run()));
        assert!(!eng.selfie.loading);
        assert!(eng.selfie.is_loaded() || eng.selfie.failed);
        let _ = eng.selfie();
        assert!(eng.take_request().is_none());
    }

    #[test]
    fn stale_background_load_is_dropped() {
        let mut eng = Engine::with_provider("cpu");
        eng.background = true;
        let _ = eng.selfie();
        let req = eng.take_request().unwrap();
        eng.replace(Engine::with_provider("cpu"));
        assert!(eng.background, "a swap keeps background mode");
        assert!(!eng.adopt(req.run()));
        assert!(!eng.selfie.is_loaded());
    }

    #[test]
    fn replace_bumps_generation_and_clears_failures() {
        let mut eng = Engine::offline();
        let fresh = Engine::load("cpu", eng.loaded()).expect("load on cpu");
        eng.replace(fresh);
        assert_eq!(eng.generation, 1);
        assert!(!eng.selfie.failed);
        assert_eq!((eng.provider.as_str(), eng.active), ("cpu", "cpu"));
        eng.replace(Engine::load("cpu", eng.loaded()).unwrap());
        assert_eq!(eng.generation, 2);
    }
}
