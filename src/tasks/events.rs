use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::future::Future;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use modio::request::filter::prelude::*;
use modio::request::mods::events::filters::EventType as EventTypeFilter;
use modio::types::games::{ApiAccessOptions, Game};
use modio::types::id;
use modio::types::mods::{EventType, MaturityOption, Mod};
use modio::util::Paginate;
use tokio::sync::mpsc;
use tokio::time::{self, Instant};
use tokio_stream::{self as stream, StreamExt};
use tracing::{debug, error, trace};
use twilight_model::channel::message::embed::Embed;
use twilight_util::builder::embed::{
    EmbedAuthorBuilder, EmbedBuilder, EmbedFieldBuilder, EmbedFooterBuilder, ImageSource,
};

use crate::bot::Context;
use crate::commands::mods::create_fields;
use crate::db::Subscription;
use crate::db::types::{ChannelId, ModId};
use crate::error::Error;
use crate::util::text::mention::Mention;
use crate::util::{self, text};

const MIN: Duration = Duration::from_mins(1);
const INTERVAL_DURATION: Duration = Duration::from_mins(5);
const THROTTLE: Duration = Duration::from_millis(30);

#[allow(clippy::too_many_lines)]
pub fn task(ctx: Context) -> impl Future<Output = ()> {
    let (sender, mut receiver) = mpsc::channel::<(BTreeSet<ChannelId>, Option<String>, Embed)>(100);

    let unknown_channels = Arc::new(RwLock::new(HashSet::new()));
    let unknown_channels2 = unknown_channels.clone();
    let subscriptions = ctx.subscriptions.clone();

    tokio::spawn(async move {
        loop {
            if let Some((channels, content, embed)) = receiver.recv().await {
                let embeds = [embed];
                let requests = channels
                    .into_iter()
                    .filter(|id| {
                        let set = unknown_channels.read().unwrap();
                        if set.contains(id) {
                            tracing::debug!("channel #{id} ignored: unknown channel");
                            false
                        } else {
                            true
                        }
                    })
                    .map(|id| {
                        let mut msg = ctx.client.create_message(*id).embeds(&embeds);
                        if let Some(content) = &content {
                            msg = msg.content(content);
                        }
                        async move { (id, msg.await) }
                    });
                let messages = stream::iter(requests).throttle(THROTTLE);

                tokio::pin!(messages);

                while let Some(fut) = messages.next().await {
                    if let (channel_id, Err(e)) = fut.await {
                        if util::is_unknown_channel_error(e.kind()) {
                            {
                                let mut set = unknown_channels.write().unwrap();
                                set.insert(channel_id);
                            }

                            if let Err(e) = subscriptions.cleanup_unknown_channels(&[channel_id]) {
                                error!("{e}");
                            }
                        } else {
                            error!("{e}");
                        }
                    } else {
                        ctx.metrics.notifications.inc();
                    }
                }
            }
        }
    });

    let mut tstamp = std::env::var("MODIO_DEBUG_TIMESTAMP")
        .ok()
        .and_then(|v| v.parse::<u64>().ok());

    async move {
        let mut interval = time::interval_at(Instant::now() + MIN, INTERVAL_DURATION);

        loop {
            let tstamp = tstamp.take().unwrap_or_else(util::current_timestamp);
            interval.tick().await;

            // Clear the unknown channels from the previous workload.
            {
                let mut set = unknown_channels2.write().unwrap();
                set.clear();
            }

            let filter = DateAdded::gt(tstamp)
                .and(EventTypeFilter::eq_any(vec![
                    EventType::MODFILE_CHANGED,
                    EventType::MOD_DELETED,
                    EventType::MOD_AVAILABLE,
                    EventType::MOD_UNAVAILABLE,
                ]))
                .order_by(Id::asc());

            let (subs, excluded_mods, excluded_users) = match ctx.subscriptions.load() {
                Ok(data) => data,
                Err(e) => {
                    error!("failed to load subscriptions: {e}");
                    continue;
                }
            };
            let excluded_mods = Arc::new(excluded_mods);
            let excluded_users = Arc::new(excluded_users);

            for (game_id, subs) in subs {
                if subs.is_empty() {
                    continue;
                }
                let modio = ctx.modio.clone();
                let sender = sender.clone();
                let subscriptions = ctx.subscriptions.clone();
                let unknown_channels = unknown_channels2.clone();
                let filter = filter.clone();
                let excluded_mods = Arc::clone(&excluded_mods);
                let excluded_users = Arc::clone(&excluded_users);

                let task = async move {
                    type Events = BTreeMap<id::ModId, Vec<(id::EventId, EventType)>>;

                    debug!("polling events at {tstamp} for game={game_id} subs: {subs:?}");

                    let game = match modio.get_game(*game_id).await {
                        Ok(game) => game.data().await?,
                        Err(e) => {
                            tracing::warn!(
                                "skipping polling: can't retrieve game (id={game_id}): {e}"
                            );

                            if e.status().map(|s| s.as_u16()) == Some(404)
                                && let Err(e) = subscriptions.cleanup_unknown_games(&[game_id])
                            {
                                error!("{e}");
                            }

                            return Ok(());
                        }
                    };

                    // - Group the events by mod
                    // - Filter `MODFILE_CHANGED` events for new mods
                    // - Ungroup the events ordered by event id
                    let events = {
                        let events = modio.get_mods_events(*game_id).filter(filter);
                        let mut paged = events.paged();

                        let mut events = Vec::new();
                        while let Some(page) = paged.next().await? {
                            events.extend(page);
                        }
                        events
                    };

                    let mut events = {
                        let mut evts = Events::new();
                        for event in events {
                            evts.entry(event.mod_id)
                                .or_default()
                                .push((event.id, event.event_type));
                        }
                        evts
                    };

                    if events.is_empty() {
                        return Ok(());
                    }

                    // Filter `MODFILE_CHANGED` events for new mods
                    for evt in &mut events.values_mut() {
                        if evt.iter().any(|(_, t)| t == &EventType::MOD_AVAILABLE) {
                            let pos = evt
                                .iter()
                                .position(|(_, t)| t == &EventType::MODFILE_CHANGED);
                            if let Some(pos) = pos {
                                evt.remove(pos);
                            }
                        }
                    }

                    // Load the mods for the events
                    let mods = {
                        let filter = Id::eq_any(events.keys().collect::<Vec<_>>());
                        let mods = modio.get_mods(*game_id).filter(filter);
                        let mut paged = mods.paged();

                        let mut mods = Vec::new();
                        while let Some(page) = paged.next().await? {
                            mods.extend(page);
                        }
                        mods
                    };

                    let events = {
                        let mut evts = Vec::new();
                        for mod_ in mods {
                            if let Some(evt) = events.get(&mod_.id) {
                                evts.push((mod_, evt));
                            }
                        }
                        evts
                    };

                    // Ungroup the events ordered by event id
                    let mut updates = BTreeMap::new();
                    for (m, evt) in &events {
                        for (event_id, event_type) in *evt {
                            updates.insert(event_id, (m, event_type));
                        }
                    }

                    for (_, (m, evt)) in updates {
                        let mut effected_channels = BTreeSet::new();

                        for Subscription {
                            channel,
                            tags,
                            events: evts,
                            explicit,
                            role,
                            ..
                        } in &subs
                        {
                            {
                                let set = unknown_channels.read().unwrap();
                                if set.contains(channel) {
                                    debug!("event ignored #{channel}: unknown channel");
                                    continue;
                                }
                            }
                            if *evt == EventType::MOD_AVAILABLE
                                && !evts.contains(crate::db::Events::NEW)
                                || *evt == EventType::MODFILE_CHANGED
                                    && !evts.contains(crate::db::Events::UPD)
                            {
                                debug!("event ignored #{channel}: {evt} for {:?}", m.name);
                                continue;
                            }
                            if let Some(users) = excluded_users.get(&(game_id, *channel))
                                && (users.contains(&m.submitted_by.username)
                                    || users.contains(&m.submitted_by.name_id))
                            {
                                debug!(
                                    "user ignored #{channel}: {evt} for {:?}/{:?}",
                                    m.submitted_by.name_id, m.name,
                                );
                                continue;
                            }
                            if let Some(mods) = excluded_mods.get(&(game_id, *channel))
                                && mods.contains(&ModId(m.id))
                            {
                                debug!("mod ignored #{channel}: {evt} for {:?}", m.name);
                                continue;
                            }
                            if !tags.is_empty() {
                                let mod_tags = m.tags.iter().map(|t| t.name.as_str()).collect();

                                // Hidden tags are saved with a leading `*`
                                let tags: HashSet<_> =
                                    tags.iter().map(|t| t.trim_start_matches('*')).collect();
                                if !tags.is_subset(&mod_tags) {
                                    debug!(
                                        "mod ignored based on tags #{channel}: {evt} for {:?}",
                                        m.name
                                    );
                                    trace!("mod tags: {mod_tags:?}; sub tags: {tags:?}");
                                    continue;
                                }
                            }
                            if !explicit && m.maturity_option.contains(MaturityOption::EXPLICIT) {
                                debug!(
                                    "mod ignored based on maturiy options #{channel}: {evt} for {:?}",
                                    m.name
                                );
                                continue;
                            }
                            if let Some(role) = role {
                                let channels = BTreeSet::from([*channel]);
                                let (content, embed) = create_mod_message(&game, m, evt);
                                let content = content
                                    .map(|c| format!("{} {c}", role.mention()))
                                    .or_else(|| Some(role.mention().to_string()));
                                if let Err(e) = sender.send((channels, content, embed)).await {
                                    error!("{e}");
                                }
                            } else {
                                effected_channels.insert(*channel);
                            }
                        }
                        if effected_channels.is_empty() {
                            debug!("no channels left to send to");
                            continue;
                        }

                        debug!(
                            "send message {} for {:?} to {:?}",
                            evt, m.name, effected_channels
                        );
                        let (content, embed) = create_mod_message(&game, m, evt);
                        if let Err(e) = sender.send((effected_channels, content, embed)).await {
                            error!("{e}");
                        }
                    }
                    Ok::<_, Error>(())
                };

                tokio::spawn(async {
                    if let Err(e) = task.await {
                        error!("{e}");
                    }
                });
            }
        }
    }
}

fn create_mod_message(game: &Game, mod_: &Mod, event_type: &EventType) -> (Option<String>, Embed) {
    let with_ddl = game
        .api_access_options
        .contains(ApiAccessOptions::ALLOW_DIRECT_DOWNLOAD);

    let embed = match *event_type {
        EventType::MOD_EDITED => create_embed(game, mod_, "The mod has been edited.", false),
        EventType::MOD_AVAILABLE => {
            let content = "A new mod is available. :tada:".to_owned();
            let embed = create_embed(game, mod_, &mod_.summary, true);
            let embed = create_fields(embed, game, mod_, true, with_ddl).build();
            return (Some(content), embed);
        }
        EventType::MOD_UNAVAILABLE => {
            create_embed(game, mod_, "The mod is now unavailable.", false)
        }
        EventType::MODFILE_CHANGED => {
            let (download, changelog) = mod_
                .modfile
                .as_ref()
                .map(|f| {
                    let link = &f.download.binary_url;
                    let no_version = || {
                        if with_ddl {
                            format!("[Download]({link})")
                        } else {
                            String::new()
                        }
                    };
                    let version = |v| {
                        if with_ddl {
                            format!("[Version {v}]({link})")
                        } else {
                            format!("Version {v}")
                        }
                    };
                    let download = f
                        .version
                        .as_ref()
                        .filter(|v| !v.is_empty())
                        .map_or_else(no_version, version);
                    let changelog = f
                        .changelog
                        .as_ref()
                        .map(text::strip_html_tags)
                        .filter(|c| !c.is_empty())
                        .map(|c| {
                            let it = c.char_indices().rev().scan(c.len(), |state, (pos, _)| {
                                if *state > 1024 {
                                    *state = pos;
                                    Some(pos)
                                } else {
                                    None
                                }
                            });
                            let pos = it.last().unwrap_or(c.len());
                            EmbedFieldBuilder::new("Changelog", c[..pos].to_owned()).inline()
                        });
                    (download, changelog)
                })
                .unwrap_or_default();

            let desc = format!("A new version is available. {download}");
            let mut embed = create_embed(game, mod_, &desc, false);
            if let Some(changelog) = changelog {
                embed = embed.field(changelog);
            }
            embed
        }
        EventType::MOD_DELETED => {
            create_embed(game, mod_, "The mod has been permanently deleted.", false)
        }
        _ => create_embed(game, mod_, "event ignored", false),
    };

    (None, embed.build())
}

fn create_embed(game: &Game, mod_: &Mod, desc: &str, big_thumbnail: bool) -> EmbedBuilder {
    let mut footer = EmbedFooterBuilder::new(mod_.submitted_by.username.clone());
    if let Some(avatar) = &mod_.submitted_by.avatar {
        footer = footer.icon_url(ImageSource::url(avatar.thumb_50x50.to_string()).unwrap());
    }

    let embed = EmbedBuilder::new()
        .title(mod_.name.clone())
        .url(mod_.profile_url.to_string())
        .description(desc)
        .author(
            EmbedAuthorBuilder::new(game.name.clone())
                .url(game.profile_url.to_string())
                .icon_url(ImageSource::url(game.icon.thumb_64x64.to_string()).unwrap()),
        )
        .footer(footer);

    if big_thumbnail {
        embed.image(ImageSource::url(mod_.logo.thumb_640x360.to_string()).unwrap())
    } else {
        embed.thumbnail(ImageSource::url(mod_.logo.thumb_320x180.to_string()).unwrap())
    }
}
