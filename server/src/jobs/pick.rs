//! Placement: which client gets a queued job. A pure function, so the
//! rules can be tested without clients, sockets or a database.

use protocol::ModelState;
use std::collections::HashMap;
use std::time::Instant;

/// A client the scheduler is considering for one job.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub client_id: String,
    /// Whether the job may run here at all: the pinned client for a pinned
    /// job, or a client in the job owner's pool for a pooled one.
    pub permitted: bool,
    /// The job's model in this client's inventory. None when the client
    /// isn't connected, doesn't have the model, or can't use it right now.
    pub model_state: Option<ModelState>,
    /// Attempts it's working on now.
    pub active: usize,
    /// One of those attempts uses a different model. llama.cpp loads one
    /// model at a time, so a request for another would be refused.
    pub busy_with_another_model: bool,
    /// When its last attempt ended. None: not since the server started.
    pub last_finished: Option<Instant>,
    /// How well the model fits here: 0 on the GPU (or unknown), 1 partly,
    /// 2 CPU only or probably too big (`FitLevel::tier`). Nothing is
    /// excluded for it: the estimate can be wrong, and the client is the one
    /// that refuses. Always 0 for pinned jobs.
    pub fit_tier: u8,
}

/// Warm models first: a loaded one answers in seconds, a cold one can take
/// a minute to load.
fn warmth(state: ModelState) -> Option<u8> {
    match state {
        ModelState::Loaded => Some(0),
        ModelState::Loading => Some(1),
        ModelState::Available => Some(2),
        ModelState::Downloading | ModelState::Failed => None,
    }
}

/// The client to place a job on, or None if no candidate is eligible.
///
/// Eligible: permitted, offering the model in a usable state, with a free
/// slot (`active < max_concurrent`), and not mid-reply with another model.
/// Among those, in order:
///
/// 1. not `avoid` (the client that just lost this job), unless it's the
///    only eligible one: it may have reconnected, but whatever lost the job
///    there may happen again;
/// 2. the best fit tier: a cold GPU beats a warm CPU;
/// 3. the model already loaded, then loading, then merely available;
/// 4. fewest active attempts;
/// 5. idle longest (spreads the load), then `client_id`, so the choice is
///    deterministic.
pub fn pick<'a>(avoid: Option<&str>, max_concurrent: usize, candidates: &'a [Candidate]) -> Option<&'a str> {
    candidates
        .iter()
        .filter(|c| c.permitted && c.active < max_concurrent && !c.busy_with_another_model)
        .filter_map(|c| Some((c, warmth(c.model_state?)?)))
        .min_by(|(a, a_warmth), (b, b_warmth)| {
            let avoided = |c: &Candidate| avoid == Some(c.client_id.as_str());
            avoided(a)
                .cmp(&avoided(b))
                .then(a.fit_tier.cmp(&b.fit_tier))
                .then(a_warmth.cmp(b_warmth))
                .then(a.active.cmp(&b.active))
                // None (never used) sorts before any time: idle longest.
                .then(a.last_finished.cmp(&b.last_finished))
                .then(a.client_id.cmp(&b.client_id))
        })
        .map(|(c, _)| c.client_id.as_str())
}

/// The model and client to place an Auto job on, in up to three passes. In
/// pass *t* it walks `models` (best first) considering only candidates with
/// `fit_tier <= t`, and takes the first model that has one free right now,
/// on the client [`pick`] would choose among them. So a smaller model that
/// fits a GPU beats a bigger one that would only run on a CPU, and the CPU
/// is used only when nothing better is free. Within a pass, capability
/// comes before warmth: a cold client with a better model beats a warm one
/// with a worse model. If none is free, None, and the job waits; it takes
/// the first that frees up, whichever it is ("the best available now", not
/// "wait for the best").
///
/// `by_model` has, for each model, the clients the job may use, each
/// described for that model. A pool job is the same call with one model.
pub fn pick_auto<'a>(
    avoid: Option<&str>,
    max_concurrent: usize,
    models: &'a [String],
    by_model: &'a HashMap<String, Vec<Candidate>>,
) -> Option<(&'a str, &'a str)> {
    (0..=2u8).find_map(|tier| {
        models.iter().find_map(|model| {
            let candidates = by_model.get(model)?;
            let within: Vec<Candidate> = candidates.iter().filter(|c| c.fit_tier <= tier).cloned().collect();
            let client = pick(avoid, max_concurrent, &within)?;
            // Hand back the caller's own string, not the copy's.
            let client = candidates.iter().find(|c| c.client_id == client)?;
            Some((model.as_str(), client.client_id.as_str()))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn candidate(id: &str, state: ModelState) -> Candidate {
        Candidate {
            client_id: id.into(),
            permitted: true,
            model_state: Some(state),
            active: 0,
            busy_with_another_model: false,
            last_finished: None,
            fit_tier: 0,
        }
    }

    #[test]
    fn warm_models_win_then_the_least_busy_client() {
        let cold = candidate("a", ModelState::Available);
        let loading = candidate("b", ModelState::Loading);
        let warm = candidate("c", ModelState::Loaded);
        assert_eq!(pick(None, 2, &[cold.clone(), loading.clone(), warm.clone()]), Some("c"));
        assert_eq!(pick(None, 2, &[cold.clone(), loading.clone()]), Some("b"));
        assert_eq!(pick(None, 2, std::slice::from_ref(&cold)), Some("a"));

        // A loaded model on a client with one reply running still beats a
        // cold one elsewhere, but between equals the idle client wins.
        let warm_busy = Candidate {
            active: 1,
            ..warm.clone()
        };
        assert_eq!(pick(None, 2, &[cold.clone(), warm_busy.clone()]), Some("c"));
        let warm_idle = candidate("d", ModelState::Loaded);
        assert_eq!(pick(None, 2, &[warm_busy, warm_idle]), Some("d"));
    }

    #[test]
    fn full_clients_and_clients_running_another_model_are_never_picked() {
        let full = Candidate {
            active: 1,
            ..candidate("a", ModelState::Loaded)
        };
        assert_eq!(pick(None, 1, std::slice::from_ref(&full)), None);
        assert_eq!(pick(None, 2, std::slice::from_ref(&full)), Some("a"), "a second slot");
        let other_model = Candidate {
            active: 1,
            busy_with_another_model: true,
            ..candidate("b", ModelState::Available)
        };
        assert_eq!(pick(None, 4, std::slice::from_ref(&other_model)), None);
        // A cold idle client is better than nothing.
        let cold = candidate("c", ModelState::Available);
        assert_eq!(pick(None, 1, &[full, other_model, cold]), Some("c"));
    }

    #[test]
    fn clients_that_cannot_run_the_model_are_never_picked() {
        let offline = Candidate {
            model_state: None,
            ..candidate("a", ModelState::Loaded)
        };
        let downloading = candidate("b", ModelState::Downloading);
        let broken = candidate("c", ModelState::Failed);
        assert_eq!(pick(None, 1, &[offline, downloading, broken]), None);
        assert_eq!(pick(None, 1, &[]), None);
    }

    #[test]
    fn the_client_that_just_lost_the_job_is_avoided_unless_it_is_the_only_one() {
        let lost = candidate("a", ModelState::Loaded);
        let other = candidate("b", ModelState::Available);
        // Even though the model is warm on the one that lost it.
        assert_eq!(pick(Some("a"), 1, &[lost.clone(), other.clone()]), Some("b"));
        assert_eq!(
            pick(Some("a"), 1, std::slice::from_ref(&lost)),
            Some("a"),
            "it reconnected"
        );
        let other_full = Candidate { active: 1, ..other };
        assert_eq!(pick(Some("a"), 1, &[lost, other_full]), Some("a"));
    }

    #[test]
    fn clients_outside_the_pool_are_never_picked() {
        let someone_elses = Candidate {
            permitted: false,
            ..candidate("a", ModelState::Loaded)
        };
        assert_eq!(pick(None, 1, std::slice::from_ref(&someone_elses)), None);
        let mine = Candidate {
            active: 1,
            ..candidate("b", ModelState::Available)
        };
        // Busy and cold, but it's the only one the job may use.
        assert_eq!(pick(None, 2, &[someone_elses, mine]), Some("b"));
    }

    #[test]
    fn ties_go_to_the_client_idle_longest_then_by_id() {
        let now = Instant::now();
        let recent = Candidate {
            last_finished: Some(now),
            ..candidate("a", ModelState::Loaded)
        };
        let earlier = Candidate {
            last_finished: Some(now - Duration::from_secs(60)),
            ..candidate("b", ModelState::Loaded)
        };
        let never = candidate("c", ModelState::Loaded);
        assert_eq!(pick(None, 1, &[recent.clone(), earlier.clone(), never]), Some("c"));
        assert_eq!(pick(None, 1, &[recent, earlier]), Some("b"));
        let (x, y) = (candidate("y", ModelState::Loaded), candidate("x", ModelState::Loaded));
        assert_eq!(pick(None, 1, &[x, y]), Some("x"), "deterministic");
    }

    fn models(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|m| m.to_string()).collect()
    }

    #[test]
    fn auto_takes_the_first_candidate_with_a_free_client() {
        let by_model = HashMap::from([
            ("big".to_string(), vec![candidate("gpu", ModelState::Available)]),
            ("small".to_string(), vec![candidate("laptop", ModelState::Available)]),
        ]);
        let list = models(&["big", "small"]);
        assert_eq!(pick_auto(None, 1, &list, &by_model), Some(("big", "gpu")));
        let reversed = models(&["small", "big"]);
        assert_eq!(pick_auto(None, 1, &reversed, &by_model), Some(("small", "laptop")));
        assert_eq!(pick_auto(None, 1, &[], &by_model), None);
    }

    #[test]
    fn auto_prefers_a_cold_better_model_over_a_warm_worse_one() {
        let by_model = HashMap::from([
            ("big".to_string(), vec![candidate("gpu", ModelState::Available)]),
            ("small".to_string(), vec![candidate("laptop", ModelState::Loaded)]),
        ]);
        assert_eq!(
            pick_auto(None, 1, &models(&["big", "small"]), &by_model),
            Some(("big", "gpu"))
        );
        // Within one model, warm still wins.
        let by_model = HashMap::from([(
            "big".to_string(),
            vec![
                candidate("cold", ModelState::Available),
                candidate("warm", ModelState::Loaded),
            ],
        )]);
        assert_eq!(pick_auto(None, 1, &models(&["big"]), &by_model), Some(("big", "warm")));
    }

    #[test]
    fn auto_falls_to_a_lower_model_when_the_higher_ones_are_busy() {
        let busy = Candidate {
            active: 1,
            ..candidate("gpu", ModelState::Loaded)
        };
        let mut by_model = HashMap::from([
            ("big".to_string(), vec![busy.clone()]),
            (
                "medium".to_string(),
                vec![Candidate {
                    busy_with_another_model: true,
                    ..candidate("gpu", ModelState::Available)
                }],
            ),
            ("small".to_string(), vec![candidate("laptop", ModelState::Available)]),
        ]);
        let list = models(&["big", "medium", "small"]);
        assert_eq!(pick_auto(None, 1, &list, &by_model), Some(("small", "laptop")));
        // Everything busy: it waits.
        by_model.insert(
            "small".into(),
            vec![Candidate {
                active: 1,
                ..candidate("laptop", ModelState::Loaded)
            }],
        );
        assert_eq!(pick_auto(None, 1, &list, &by_model), None);
        // Whichever frees first takes it, even the lowest.
        by_model.insert("small".into(), vec![candidate("laptop", ModelState::Loaded)]);
        assert_eq!(pick_auto(None, 1, &list, &by_model), Some(("small", "laptop")));
    }

    #[test]
    fn auto_skips_disabled_models_and_clients_outside_the_pool() {
        let by_model = HashMap::from([
            // Free, but switched off: it isn't in the job's candidates.
            ("disabled".to_string(), vec![candidate("a", ModelState::Loaded)]),
            // Only on someone else's client.
            (
                "big".to_string(),
                vec![Candidate {
                    permitted: false,
                    ..candidate("theirs", ModelState::Loaded)
                }],
            ),
            ("small".to_string(), vec![candidate("mine", ModelState::Available)]),
        ]);
        assert_eq!(
            pick_auto(None, 1, &models(&["big", "small"]), &by_model),
            Some(("small", "mine"))
        );
        // A candidate nobody offers at all is skipped too.
        assert_eq!(
            pick_auto(None, 1, &models(&["gone", "small"]), &by_model),
            Some(("small", "mine"))
        );
    }

    fn tiered(id: &str, state: ModelState, fit_tier: u8) -> Candidate {
        Candidate {
            fit_tier,
            ..candidate(id, state)
        }
    }

    #[test]
    fn a_cold_gpu_beats_a_warm_cpu_and_warmth_decides_within_a_tier() {
        let cold_gpu = tiered("gpu", ModelState::Available, 0);
        let warm_cpu = tiered("cpu", ModelState::Loaded, 2);
        assert_eq!(pick(None, 1, &[warm_cpu.clone(), cold_gpu.clone()]), Some("gpu"));
        let warm_gpu = tiered("gpu2", ModelState::Loaded, 0);
        assert_eq!(pick(None, 1, &[cold_gpu, warm_gpu, warm_cpu]), Some("gpu2"));
    }

    #[test]
    fn auto_prefers_a_smaller_model_that_fits_a_gpu() {
        // `big` is only on the laptop, which would run it on its CPU;
        // `small` fits the laptop's GPU.
        let by_model = HashMap::from([
            ("big".to_string(), vec![tiered("laptop", ModelState::Available, 2)]),
            ("small".to_string(), vec![tiered("laptop", ModelState::Available, 0)]),
        ]);
        assert_eq!(
            pick_auto(None, 1, &models(&["big", "small"]), &by_model),
            Some(("small", "laptop"))
        );
    }

    #[test]
    fn auto_with_the_gpu_busy_takes_the_small_model_not_the_cpu() {
        // `big` is busy on the desktop's GPU, free on the laptop's CPU;
        // `small` is free on the laptop's GPU.
        let by_model = HashMap::from([
            (
                "big".to_string(),
                vec![
                    Candidate {
                        active: 1,
                        ..tiered("desktop", ModelState::Loaded, 0)
                    },
                    tiered("laptop", ModelState::Available, 2),
                ],
            ),
            ("small".to_string(), vec![tiered("laptop", ModelState::Available, 0)]),
        ]);
        assert_eq!(
            pick_auto(None, 1, &models(&["big", "small"]), &by_model),
            Some(("small", "laptop"))
        );
    }

    #[test]
    fn auto_uses_tier_2_when_tiers_0_and_1_are_busy() {
        let busy = |id: &str, tier: u8| Candidate {
            active: 1,
            ..tiered(id, ModelState::Loaded, tier)
        };
        let by_model = HashMap::from([
            (
                "big".to_string(),
                vec![busy("desktop", 0), tiered("laptop", ModelState::Available, 2)],
            ),
            ("small".to_string(), vec![busy("tablet", 1)]),
        ]);
        assert_eq!(
            pick_auto(None, 1, &models(&["big", "small"]), &by_model),
            Some(("big", "laptop"))
        );
    }
}
