use super::context::{NlpComplexity, classify_nlp_complexity};
use crate::Error;
use crate::json::Value;
use crate::shell::{ShellSession, clean_display, ensure_repo_git_exclude};
use std::path::Path;

impl ShellSession {
    fn automatic_profile(&mut self, profile: &Value) -> Option<Value> {
        match crate::fleet::check_profile_binding(&self.config, profile, &self.environment)
            .and_then(|()| crate::fleet::with_profile(&self.config, profile))
        {
            Ok(config) => Some(config),
            Err(error) => {
                self.agent_progress(&format!("Skipped automatic profile: {}", error.message));
                None
            }
        }
    }

    pub fn format_route_status(&self) -> Result<String, Error> {
        let model = self
            .config
            .get("llm")
            .and_then(|l| l.get("model"))
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "(unset)".to_owned());
        let profile = self
            .fleet_profile_id
            .clone()
            .unwrap_or_else(|| "(default)".to_owned());
        let last_route = self.last_route_summary.as_deref().unwrap_or("-");
        Ok(format!(
            "Auto-route mode: {}\nActive profile: {profile}\nActive model: {model}\nLast NLP route: {last_route}\n",
            self.auto_route_mode
        ))
    }

    pub(in crate::shell) fn select_nlp_fleet_llm(
        &mut self,
        user_text: &str,
        base_llm: Value,
    ) -> Value {
        let complexity = classify_nlp_complexity(user_text);
        let (task_class, difficulty, tier_name) = match complexity {
            NlpComplexity::Fast => ("docs", 1_u8, "fast"),
            NlpComplexity::Standard => ("feat", 2_u8, "standard"),
            NlpComplexity::Deep => ("feat", 4_u8, "deep"),
        };
        let current_model = base_llm
            .get("model")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_default();
        let current_base_url = base_llm
            .get("base_url")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_default();

        if self.auto_route_mode == "off" {
            self.last_route_summary = Some(format!(
                "tier={tier_name} (difficulty {difficulty}, task_class={task_class}) -> pinned model={current_model}"
            ));
            return base_llm;
        }

        let root = self.current_root();
        let Ok(loaded) =
            crate::fleet::load_with_env(&root, Some(&self.installation), Some(&self.environment))
        else {
            self.last_route_summary = Some(format!(
                "tier={tier_name} (difficulty {difficulty}, task_class={task_class}) -> model={current_model}"
            ));
            return base_llm;
        };
        if loaded.profiles().is_empty() {
            self.last_route_summary = Some(format!(
                "tier={tier_name} (difficulty {difficulty}, task_class={task_class}) -> model={current_model}"
            ));
            return base_llm;
        }

        let should_auto_pick = self.auto_route_mode == "on"
            || self.route_next
            || (self.auto_route_mode == "auto"
                && complexity != NlpComplexity::Deep
                && current_model.to_lowercase().contains("deepseek-v4"));

        if should_auto_pick {
            if complexity != NlpComplexity::Deep {
                let fast_prof = loaded
                    .profiles()
                    .iter()
                    .find(|p| {
                        let pv = p.as_value();
                        let b = clean_display(pv.get("base_url"), "");
                        let m = clean_display(pv.get("model"), "").to_lowercase();
                        !current_base_url.is_empty()
                            && b.eq_ignore_ascii_case(&current_base_url)
                            && (m.contains("qwen") || m.contains("flash") || m.contains("coder"))
                    })
                    .or_else(|| {
                        loaded.profiles().iter().find(|p| {
                            let pv = p.as_value();
                            let b = clean_display(pv.get("base_url"), "");
                            let m = clean_display(pv.get("model"), "").to_lowercase();
                            !b.contains("127.0.0.1")
                                && !b.contains("localhost")
                                && (m.contains("qwen")
                                    || m.contains("flash")
                                    || m.contains("coder"))
                        })
                    });
                if let Some(fast_prof) = fast_prof {
                    if let Some(routed_cfg) = self.automatic_profile(fast_prof.as_value()) {
                        if let Some(routed_llm) = routed_cfg.get("llm").cloned() {
                            let pid = clean_display(fast_prof.as_value().get("id"), "auto");
                            let pmodel =
                                clean_display(fast_prof.as_value().get("model"), &current_model);
                            self.last_route_summary = Some(format!(
                                "tier={tier_name} (difficulty {difficulty}, task_class={task_class}) -> profile={pid} model={pmodel}"
                            ));
                            return routed_llm;
                        }
                    }
                }
            }
            let empty_caps = Value::object(Vec::new());
            let fleet_val = loaded.as_value();
            if let Ok(Some(rv)) = crate::fleet::choose_route(&crate::fleet::RouteOptions {
                fleet: &fleet_val,
                capabilities: &empty_caps,
                records: &[],
                task_class,
                difficulty,
                context_required: 16_384,
                profile_id: None,
                seat: "coder",
                excluded_profile_ids: &[],
                queue_depth: None,
                now: 0,
            }) {
                if let Some(best_id) = rv
                    .get("profileId")
                    .or_else(|| rv.get("id"))
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                {
                    if let Ok(prof) = crate::fleet::get_profile(&loaded, &Value::string(&best_id)) {
                        let pmodel = clean_display(prof.as_value().get("model"), &current_model);
                        if complexity == NlpComplexity::Deep
                            || !pmodel.to_lowercase().contains("deepseek-v4")
                        {
                            if let Some(routed_cfg) = self.automatic_profile(prof.as_value()) {
                                if let Some(routed_llm) = routed_cfg.get("llm").cloned() {
                                    self.last_route_summary = Some(format!(
                                        "tier={tier_name} (difficulty {difficulty}, task_class={task_class}) -> profile={best_id} model={pmodel}"
                                    ));
                                    return routed_llm;
                                }
                            }
                        }
                    }
                }
            }
        }

        let active_prof = self.fleet_profile_id.as_deref().unwrap_or("active");
        self.last_route_summary = Some(format!(
            "tier={tier_name} (difficulty {difficulty}, task_class={task_class}) -> profile={active_prof} model={current_model}"
        ));
        base_llm
    }

    pub(in crate::shell) fn ensure_reachable_fleet_endpoint(&mut self, root: &Path) {
        if !self.live_output || self.auto_route_mode == "off" {
            return;
        }
        let _ = ensure_repo_git_exclude(root);
        let is_url_reachable = |raw_url: &str| -> bool {
            let Ok(parsed) = url::Url::parse(raw_url) else {
                return false;
            };
            let Some(host) = parsed.host_str() else {
                return false;
            };
            let port = parsed.port_or_known_default().unwrap_or(80);
            use std::net::ToSocketAddrs;
            let Ok(mut addrs) = (host, port).to_socket_addrs() else {
                return false;
            };
            addrs.any(|addr| {
                std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(2000))
                    .is_ok()
            })
        };
        let cur_url = self
            .config
            .get("llm")
            .and_then(|l| l.get("base_url"))
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_default();
        let Ok(fleet_cat) =
            crate::fleet::load_with_env(root, Some(&self.installation), Some(&self.environment))
                .or_else(|_| {
                    crate::fleet::load_with_env(
                        &self.installation,
                        Some(&self.installation),
                        Some(&self.environment),
                    )
                })
        else {
            return;
        };
        if self.fleet_profile_id.is_none() && cur_url.contains("aperture.xen.blackmesaresearch.ai")
        {
            for prof in fleet_cat.profiles().iter().rev() {
                let pv = prof.as_value();
                let b = clean_display(pv.get("base_url"), "");
                let pid = clean_display(pv.get("id"), "");
                let hw = clean_display(pv.get("hardware"), "");
                if !b.is_empty()
                    && !pid.is_empty()
                    && !b.contains("aperture.xen.blackmesaresearch.ai")
                    && hw.starts_with("dgx-spark")
                    && is_url_reachable(&b)
                {
                    if let Some(routed) = self.automatic_profile(pv) {
                        self.config = routed;
                        self.fleet_profile_id = Some(pid);
                        self.sync_model_display();
                        return;
                    }
                }
            }
        }
        if !cur_url.is_empty() && is_url_reachable(&cur_url) {
            return;
        }
        for prof in fleet_cat.profiles().iter().rev() {
            let pv = prof.as_value();
            let b = clean_display(pv.get("base_url"), "");
            let pid = clean_display(pv.get("id"), "");
            if !b.is_empty() && !pid.is_empty() && is_url_reachable(&b) {
                if let Some(routed) = self.automatic_profile(pv) {
                    self.config = routed;
                    self.fleet_profile_id = Some(pid);
                    self.sync_model_display();
                    return;
                }
            }
        }
    }
}
