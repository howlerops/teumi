//! `/rules`: the rules the agent hears when it breaks them, seen, made out of
//! the user's words and removed (`teumi_core::rules` has the files).

use crate::dispatch::ServerState;
use std::path::PathBuf;
use std::sync::Arc;
use teumi_core::rules::{self, Draft, Rule};
use teumi_core::SessionId;
use teumi_protocol::{HouseRule, Payload};

/// Where a session's rules are; without one, those of the server's folder.
struct Place {
    dir: PathBuf,
    home: Option<PathBuf>,
}

impl Place {
    async fn of(state: &Arc<ServerState>, id: Option<SessionId>) -> Result<Self, String> {
        let dir = match id {
            Some(id) => crate::side::known(state, id).await?.working_dir(),
            None => state.working_dir.clone(),
        };
        let home = state.hub.skills().home().map(PathBuf::from);
        Ok(Self { dir, home })
    }

    fn reply(&self, draft: Option<HouseRule>, text: Option<String>) -> Payload {
        let (rules, wrong) = rules::list(&self.dir, self.home.as_deref());
        let broken = wrong.into_iter().map(|line| {
            let (source, why) = line
                .split_once(": ")
                .unwrap_or((&line, "it cannot be used"));
            let file = source.rsplit('/').next().unwrap_or_default();
            HouseRule {
                source: source.to_string(),
                name: file.trim_end_matches(".md").to_string(),
                wrong: Some(why.to_string()),
                ..HouseRule::default()
            }
        });
        Payload::Rules {
            rows: rules.iter().map(wire).chain(broken).collect(),
            draft,
            text,
        }
    }
}

fn wire(rule: &Rule) -> HouseRule {
    HouseRule {
        source: rule.source.clone(),
        name: rule.name().to_string(),
        text: rule.text.clone(),
        on: rule.on.label().to_string(),
        pattern: rule.pattern().to_string(),
        files: rule.files.clone(),
        ..HouseRule::default()
    }
}

pub(crate) async fn list(
    state: &Arc<ServerState>,
    id: Option<SessionId>,
) -> Result<Payload, String> {
    Ok(Place::of(state, id).await?.reply(None, None))
}

pub(crate) async fn draft(
    state: &Arc<ServerState>,
    id: Option<SessionId>,
    words: &str,
) -> Result<Payload, String> {
    let place = Place::of(state, id).await?;
    let (known, _) = rules::list(&place.dir, place.home.as_deref());
    let old = words.split_once(':').and_then(|(name, rest)| {
        let old = known.iter().find(|rule| rule.name() == name.trim())?;
        Some((old, rest))
    });
    let (old, words) = old.map_or((None, words), |(old, rest)| (Some(old), rest));
    if words.trim().is_empty() {
        return Err("say what the rule is: /rules no unwrap outside tests".into());
    }
    if let Some(setup) = state.hub.provider_setup() {
        return Err(setup.reason);
    }
    let engine = crate::pages::engine(state, id).await?;
    let draft = engine.draft_rule(id, words, old).await?;
    let rule = draft.rule()?;
    let found = rules::found(&rule, &place.dir).await;
    let draft = HouseRule {
        source: old.map(|rule| rule.source.clone()).unwrap_or_default(),
        name: old.map_or(draft.name, |rule| rule.name().to_string()),
        breaks: draft.breaks,
        found,
        ..wire(&rule)
    };
    Ok(place.reply(Some(draft), None))
}

pub(crate) async fn save(
    state: &Arc<ServerState>,
    id: Option<SessionId>,
    rule: HouseRule,
    personal: bool,
) -> Result<Payload, String> {
    let place = Place::of(state, id).await?;
    let old = (!rule.source.is_empty()).then_some(rule.source.as_str());
    let draft = Draft {
        name: rule.name,
        on: rule.on,
        pattern: rule.pattern,
        files: rule.files,
        text: rule.text,
        breaks: rule.breaks,
    };
    let source = rules::save(&place.dir, place.home.as_deref(), &draft, personal, old)?;
    let text = format!("saved {source}: the agent hears it when it breaks it");
    Ok(place.reply(None, Some(text)))
}

pub(crate) async fn remove(
    state: &Arc<ServerState>,
    id: Option<SessionId>,
    source: &str,
) -> Result<Payload, String> {
    let place = Place::of(state, id).await?;
    rules::remove(&place.dir, place.home.as_deref(), source)?;
    Ok(place.reply(None, Some(format!("removed {source}"))))
}
