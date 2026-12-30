//! Drops: how far along each one is, and claiming the finished ones.
//!
//! The list is Twitch's own inventory, read with the two persisted queries its
//! Drops page sends: one names the campaigns made of timed drops, the other the
//! newer ones made of reward groups. Both become the same rows. In between,
//! `user-drop-events` pushes move a row's minutes or finish it.
//!
//! Nothing here watches anything: Twitch counts the minutes while a channel is
//! watched or recorded (`notes/points-and-drops.md`). A finished drop is claimed
//! at once while `Config::claim_drops` is on, and otherwise when the user asks.

use std::collections::HashMap;
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use siphon_shared::riffle::DropGoal;
use siphon_shared::riffle::DropState;
use siphon_shared::riffle::DropView;
use siphon_shared::riffle::LogLevel;
use siphon_shared::riffle::LogSource;
use siphon_shared::riffle::RpcError;
use siphon_shared::riffle::Update;
use sonic_rs::Value;
use sonic_rs::json;

use crate::app::App;
use crate::app::JobDone;
use crate::http::Client;
use crate::http::Replay;
use crate::time::parse_iso_ms;
use crate::utils::Few as _;
use crate::utils::Generation;
use crate::watchpoints::answer_data;
use crate::watchpoints::is_sha256_hex;
use crate::watchpoints::num_field;
use crate::watchpoints::post_authed;
use crate::watchpoints::push_fields;
use crate::watchpoints::str_field;

/// `Inventory`, `ViewerRewardDropInventory` and `DropsPage_ClaimDropRewards` as
/// Twitch's Drops page sends them (its public scripts, 2026-12-27).
const INVENTORY_HASH: &str = "5327cc774d7423990c03e57aed7eb3ad66275ffcb7079d91055771f065fd4cc4";
const REWARDS_HASH: &str = "828f9f0bdbc735ce3162519717f918b811902984580389a67ad733c684291e62";
const CLAIM_HASH: &str = "3b8a08f5a35dc95d7de229dea731a106a9aa9fa2e84c8f693fd159943f273e4f";

const _: () = assert!(
    is_sha256_hex(INVENTORY_HASH) && is_sha256_hex(REWARDS_HASH) && is_sha256_hex(CLAIM_HASH)
);

/// How often the list is read when no push asks for it sooner.
const READ_EVERY: Duration = Duration::from_mins(15);
const RETRY_AFTER: Duration = Duration::from_mins(1);
/// How long the inventory takes to catch up with a push or a claim; Twitch's
/// page waits as long.
const SETTLE: Duration = Duration::from_secs(3);
/// How long a claimed drop that a read still lists is taken for a stale answer.
const CLAIM_LAG: Duration = Duration::from_mins(1);
/// How long a refused claim waits before it is sent again unasked.
const RECLAIM_AFTER: Duration = Duration::from_hours(1);

/// One unclaimed drop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountDrop {
    id: u128,
    /// What Twitch claims it by.
    instance: String,
    /// The account's minutes or subs so far.
    progress: u32,
    goal: DropGoal,
    ready: bool,
    locked: bool,
    name: String,
    campaign: String,
    game: Option<String>,
    picture_url: Option<String>,
    ends_at_ms: Option<i64>,
    link_url: Option<String>,
}

/// Why Twitch turned a claim down, and when.
struct Refusal {
    drop: u128,
    reason: String,
    at: Instant,
}

/// The drops of the signed-in account.
#[derive(Default)]
pub struct Drops {
    /// `None` until the first read of this sign-in succeeds.
    list: Option<Vec<AccountDrop>>,
    claiming: Vec<u128>,
    /// The last answer to a claim that failed, until one succeeds.
    refused: Vec<Refusal>,
    /// When each drop of this run was claimed.
    claimed: Vec<(u128, Instant)>,
    /// Each picture's content id by URL; `None` is one that could not be had.
    pictures: HashMap<String, Option<u128>>,
    picture_in_flight: bool,
    /// Which sign-in this belongs to; a job started for an earlier one reports
    /// about another account.
    epoch: Generation,
    reading: bool,
    /// When the next read is due; `None` is now.
    read_at: Option<Instant>,
}

impl Drops {
    pub(crate) fn view(&self) -> Option<Vec<DropView>> {
        let list = self.list.as_ref()?;
        Some(list.iter().map(|drop| self.row(drop)).collect())
    }

    fn refusal(&self, id: u128) -> Option<&Refusal> {
        self.refused.iter().find(|refusal| refusal.drop == id)
    }

    fn row(&self, drop: &AccountDrop) -> DropView {
        let state = if self.claiming.contains(&drop.id) {
            DropState::Claiming
        } else if let Some(refusal) = self.refusal(drop.id) {
            DropState::Refused(refusal.reason.clone())
        } else if drop.ready {
            DropState::Claimable
        } else if drop.locked {
            DropState::Locked
        } else {
            DropState::InProgress
        };
        DropView {
            id: drop.id,
            name: drop.name.clone(),
            campaign: drop.campaign.clone(),
            game: drop.game.clone(),
            picture: drop
                .picture_url
                .as_ref()
                .and_then(|url| self.pictures.get(url).copied().flatten()),
            progress: drop.progress,
            goal: drop.goal,
            state,
            ends_at_ms: drop.ends_at_ms,
            link_url: drop.link_url.clone(),
        }
    }

    /// Asks for a read `after` from now, unless one is due sooner.
    fn read_after(&mut self, after: Duration) {
        let at = Instant::now() + after;
        self.read_at = self.read_at.map(|due| due.min(at));
    }

    fn find(&mut self, id: u128) -> Option<&mut AccountDrop> {
        self.list.as_mut()?.iter_mut().find(|drop| drop.id == id)
    }

    /// Takes what a read answered. Returns whether the list changed.
    fn update(&mut self, mut list: Vec<AccountDrop>, now: Instant) -> bool {
        self.claimed
            .retain(|(_, at)| now.duration_since(*at) < CLAIM_LAG);
        list.retain(|drop| !self.claimed.iter().any(|(id, _)| *id == drop.id));
        let before = self.list.as_deref().unwrap_or_default();
        self.refused.retain(|refusal| {
            let id = refusal.drop;
            let waited_for_link = before
                .iter()
                .any(|drop| drop.id == id && drop.link_url.is_some());
            list.iter().any(|drop| {
                drop.id == id && drop.ready && !(waited_for_link && drop.link_url.is_none())
            })
        });
        if self.list.as_ref() == Some(&list) {
            return false;
        }
        self.list = Some(list);
        true
    }

    /// The finished drops to claim unasked. One that was just refused waits, so
    /// that the read after each claim does not send it straight back.
    fn due_claims(&self, now: Instant) -> Vec<u128> {
        self.list
            .iter()
            .flatten()
            .filter(|drop| drop.ready && !self.claiming.contains(&drop.id))
            .filter(|drop| {
                self.refusal(drop.id)
                    .is_none_or(|refusal| now.duration_since(refusal.at) >= RECLAIM_AFTER)
            })
            .map(|drop| drop.id)
            .collect()
    }

    /// The next picture that has not been asked for.
    fn missing_picture(&self) -> Option<String> {
        self.list
            .iter()
            .flatten()
            .filter_map(|drop| drop.picture_url.as_ref())
            .find(|url| !self.pictures.contains_key(*url))
            .cloned()
    }
}

/// What can be claimed first, then what ends soonest. Twitch's own order is kept
/// within a campaign, where one drop unlocks the next.
fn sort(list: &mut [AccountDrop]) {
    list.sort_by_key(|drop| (!drop.ready, drop.ends_at_ms.unwrap_or(i64::MAX)));
}

/// A drop or campaign id, which Twitch writes as a UUID.
fn parse_uuid(text: &str) -> Option<u128> {
    let digits = text.replace('-', "");
    (digits.len() == 32)
        .then(|| u128::from_str_radix(&digits, 16).ok())
        .flatten()
}

fn non_empty(text: Option<String>) -> Option<String> {
    text.filter(|text| !text.is_empty())
}

// Typed mirrors of the two answers. Every layer Twitch may leave out is an
// `Option`, so one odd campaign costs that campaign and not the list.
#[derive(Debug, Deserialize)]
struct Answer<T> {
    #[serde(rename = "currentUser")]
    user: Option<User<T>>,
}

#[derive(Debug, Deserialize)]
struct User<T> {
    inventory: Option<T>,
}

#[derive(Debug, Deserialize)]
struct TimedInventory {
    #[serde(rename = "dropCampaignsInProgress")]
    campaigns: Option<Vec<TimedCampaign>>,
}

#[derive(Debug, Deserialize)]
struct RewardInventory {
    #[serde(rename = "viewerRewardDropCampaignsInProgress")]
    campaigns: Option<Vec<RewardCampaign>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TimedCampaign {
    id: String,
    name: Option<String>,
    end_at: Option<String>,
    #[serde(rename = "accountLinkURL")]
    account_link_url: Option<String>,
    #[serde(rename = "self")]
    own: Option<OwnCampaign>,
    game: Option<Named>,
    time_based_drops: Option<Vec<TimedDrop>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OwnCampaign {
    is_account_connected: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct Named {
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TimedDrop {
    id: String,
    name: Option<String>,
    end_at: Option<String>,
    required_minutes_watched: Option<u32>,
    required_subs: Option<u32>,
    benefit_edges: Option<Vec<BenefitEdge>>,
    #[serde(rename = "self")]
    own: Option<OwnDrop>,
}

#[derive(Debug, Deserialize)]
struct BenefitEdge {
    benefit: Option<Benefit>,
}

#[derive(Debug, Deserialize)]
struct Benefit {
    name: Option<String>,
    #[serde(rename = "imageAssetURL")]
    image: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OwnDrop {
    has_preconditions_met: Option<bool>,
    current_minutes_watched: Option<u32>,
    current_subs: Option<u32>,
    is_claimed: Option<bool>,
    #[serde(rename = "dropInstanceID")]
    instance: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RewardCampaign {
    id: String,
    name: Option<String>,
    end_at: Option<String>,
    reward_groups: Option<Vec<RewardGroup>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RewardGroup {
    id: String,
    name: Option<String>,
    progress_criteria: Option<Criteria>,
    rewards: Option<Vec<Reward>>,
    #[serde(rename = "self")]
    own: Option<OwnGroup>,
}

#[derive(Debug, Deserialize)]
struct Criteria {
    requirements: Option<Requirements>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Requirements {
    minutes_watched: Option<u32>,
    subs: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct Reward {
    name: Option<String>,
    #[serde(rename = "thumbnailURL")]
    image: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OwnGroup {
    status: Option<GroupStatus>,
    current_minutes_watched: Option<u32>,
    current_subs: Option<u32>,
    has_preconditions_met: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum GroupStatus {
    Claimable,
    InProgress,
    /// Claimed, fulfilled, expired, or something newer.
    #[serde(other)]
    Over,
}

/// What a drop asks for, with how much of it is done. `None` asks for something
/// that has no progress to show.
fn goal(
    minutes: Option<u32>,
    subs: Option<u32>,
    minutes_done: Option<u32>,
    subs_done: Option<u32>,
) -> Option<(DropGoal, u32)> {
    match (minutes.unwrap_or(0), subs.unwrap_or(0)) {
        (0, 0) => None,
        (0, subs) => Some((DropGoal::Subs(subs), subs_done.unwrap_or(0))),
        (minutes, _) => Some((DropGoal::Minutes(minutes), minutes_done.unwrap_or(0))),
    }
}

impl TimedCampaign {
    fn into_drops(self, user_id: u64) -> Vec<AccountDrop> {
        let connected = self
            .own
            .and_then(|own| own.is_account_connected)
            .unwrap_or(true);
        let link_url = non_empty(self.account_link_url).filter(|_| !connected);
        let campaign = self.name.unwrap_or_default();
        let game = non_empty(self.game.and_then(|game| game.name));
        let campaign_end = self.end_at.as_deref().and_then(parse_iso_ms);
        self.time_based_drops
            .into_iter()
            .flatten()
            .filter_map(|drop| {
                let own = drop.own?;
                let (goal, progress) = goal(
                    drop.required_minutes_watched,
                    drop.required_subs,
                    own.current_minutes_watched,
                    own.current_subs,
                )?;
                if own.is_claimed == Some(true) {
                    return None;
                }
                let locked = own.has_preconditions_met == Some(false);
                let instance = non_empty(own.instance);
                let benefit = drop
                    .benefit_edges
                    .into_iter()
                    .flatten()
                    .find_map(|edge| edge.benefit);
                let (reward, picture_url) = benefit.map_or((None, None), |benefit| {
                    (non_empty(benefit.name), non_empty(benefit.image))
                });
                Some(AccountDrop {
                    id: parse_uuid(&drop.id)?,
                    ready: instance.is_some() || (!locked && progress >= goal.amount()),
                    // The id Twitch's page builds when the answer has none yet.
                    instance: instance
                        .unwrap_or_else(|| format!("{user_id}#{}#{}", self.id, drop.id)),
                    progress,
                    goal,
                    locked,
                    name: reward.or(drop.name).unwrap_or_default(),
                    campaign: campaign.clone(),
                    game: game.clone(),
                    picture_url,
                    ends_at_ms: drop
                        .end_at
                        .as_deref()
                        .and_then(parse_iso_ms)
                        .or(campaign_end),
                    link_url: link_url.clone(),
                })
            })
            .collect()
    }
}

impl RewardCampaign {
    /// Only what the account has started: these campaigns list every tier they
    /// offer, such as each number of gifted subs.
    fn into_drops(self, user_id: u64) -> Vec<AccountDrop> {
        let campaign = self.name.unwrap_or_default();
        let ends_at_ms = self.end_at.as_deref().and_then(parse_iso_ms);
        self.reward_groups
            .into_iter()
            .flatten()
            .filter_map(|group| {
                let own = group.own?;
                let asks = group
                    .progress_criteria
                    .and_then(|criteria| criteria.requirements)?;
                let (goal, progress) = goal(
                    asks.minutes_watched,
                    asks.subs,
                    own.current_minutes_watched,
                    own.current_subs,
                )?;
                let ready = match own.status? {
                    GroupStatus::Claimable => true,
                    GroupStatus::InProgress if progress > 0 => false,
                    GroupStatus::InProgress | GroupStatus::Over => return None,
                };
                let (reward, picture_url) = group
                    .rewards
                    .and_then(|rewards| rewards.into_iter().next())
                    .map_or((None, None), |reward| {
                        (non_empty(reward.name), non_empty(reward.image))
                    });
                Some(AccountDrop {
                    id: parse_uuid(&group.id)?,
                    instance: format!("{user_id}#{}#{}", self.id, group.id),
                    progress,
                    goal,
                    ready,
                    locked: own.has_preconditions_met == Some(false),
                    name: reward.or(group.name).unwrap_or_default(),
                    campaign: campaign.clone(),
                    game: None,
                    picture_url,
                    ends_at_ms,
                    link_url: None,
                })
            })
            .collect()
    }
}

/// Who a request is made as.
struct Credential {
    access: String,
    device_id: u128,
    session_id: u128,
    user_id: u64,
}

async fn read_inventory<T: DeserializeOwned>(
    client: &Client,
    who: &Credential,
    operation: &str,
    hash: &str,
) -> Result<Option<T>, String> {
    let body = json!({
        "operationName": operation,
        "variables": {},
        "extensions": { "persistedQuery": { "version": 1, "sha256Hash": hash } },
    });
    let (status, value) = post_authed(
        client,
        &who.access,
        who.device_id,
        who.session_id,
        &body,
        Replay::Safe,
    )
    .await?;
    parse_inventory(answer_data(operation, status, &value)?)
}

fn parse_inventory<T: DeserializeOwned>(data: &Value) -> Result<Option<T>, String> {
    let answer: Answer<T> = sonic_rs::from_value(data).map_err(|error| error.to_string())?;
    // A dead token still gets an answer, for nobody.
    let user = answer.user.ok_or("Twitch answered for no account")?;
    Ok(user.inventory)
}

async fn fetch_drops(client: &Client, who: &Credential) -> Result<Vec<AccountDrop>, String> {
    let timed: Option<TimedInventory> =
        read_inventory(client, who, "Inventory", INVENTORY_HASH).await?;
    let rewards: Option<RewardInventory> =
        read_inventory(client, who, "ViewerRewardDropInventory", REWARDS_HASH).await?;
    Ok(collect(timed, rewards, who.user_id))
}

fn collect(
    timed: Option<TimedInventory>,
    rewards: Option<RewardInventory>,
    user_id: u64,
) -> Vec<AccountDrop> {
    let timed = timed
        .and_then(|inventory| inventory.campaigns)
        .into_iter()
        .flatten()
        .flat_map(|campaign| campaign.into_drops(user_id));
    let rewards = rewards
        .and_then(|inventory| inventory.campaigns)
        .into_iter()
        .flatten()
        .flat_map(|campaign| campaign.into_drops(user_id));
    let mut seen = HashSet::new();
    let mut list: Vec<AccountDrop> = timed
        .chain(rewards)
        .filter(|drop| seen.insert(drop.id))
        .collect();
    sort(&mut list);
    list
}

async fn claim(client: &Client, who: &Credential, instance: &str) -> Result<(), String> {
    let body = json!({
        "operationName": "DropsPage_ClaimDropRewards",
        "variables": { "input": { "dropInstanceID": instance } },
        "extensions": { "persistedQuery": { "version": 1, "sha256Hash": CLAIM_HASH } },
    });
    let (status, value) = post_authed(
        client,
        &who.access,
        who.device_id,
        who.session_id,
        &body,
        Replay::Never,
    )
    .await?;
    parse_claim(answer_data("the claim", status, &value)?)
}

/// Whether the drop is the account's now. The statuses that count as claimed are
/// the ones Twitch's page accepts.
fn parse_claim(data: &Value) -> Result<(), String> {
    use sonic_rs::JsonValueTrait as _;

    let answer = &data["claimDropRewards"];
    if !answer.is_object() {
        return Err("Twitch did not answer the claim".to_owned());
    }
    let error = &answer["error"];
    if !error.is_null() {
        return Err(match str_field(error, &["code"]) {
            Some("ACCOUNT_LINK_REQUIRED") => "Link your game account first".to_owned(),
            code => format!(
                "Twitch refused: {}",
                str_field(error, &["message"])
                    .filter(|message| !message.is_empty())
                    .or(code)
                    .unwrap_or("no reason given")
            ),
        });
    }
    match str_field(answer, &["status"]) {
        None | Some("ELIGIBLE_FOR_ALL" | "LIMITED" | "DROP_INSTANCE_ALREADY_CLAIMED") => Ok(()),
        Some("EXPIRED") => Err("This drop has expired".to_owned()),
        Some("ENTITLEMENT_LIMIT_REACHED") => {
            Err("You already have as many of these as you can get".to_owned())
        }
        Some(status) => Err(format!("Twitch refused: {status}")),
    }
}

impl App {
    fn drops_credential(&mut self) -> Option<Credential> {
        let user_id = self.config.account.as_ref()?.user_id;
        let (access, device_id, session_id) = self.authed_parts()?;
        Some(Credential {
            access,
            device_id,
            session_id,
            user_id,
        })
    }

    /// When the next read is due, for the loop's deadline. `None` while signed
    /// out or while one runs, whose answer wakes the loop.
    pub(crate) fn drops_deadline(&self) -> Option<Instant> {
        (self.watchpoints_ready() && !self.drops.reading)
            .then(|| self.drops.read_at.unwrap_or_else(Instant::now))
    }

    pub(crate) fn drops_tick(&mut self) {
        if self.drops_deadline().is_none_or(|due| Instant::now() < due) {
            return;
        }
        let Some(who) = self.drops_credential() else {
            return;
        };
        self.drops.reading = true;
        self.drops.read_at = Some(Instant::now() + READ_EVERY);
        let client = Rc::clone(&self.client);
        let epoch = self.drops.epoch;
        self.spawn_job(async move { JobDone::DropsRead(epoch, fetch_drops(&client, &who).await) });
    }

    /// Forgets the account's drops; the next one's are read when it signs in.
    pub(crate) fn reset_drops(&mut self) {
        let mut epoch = self.drops.epoch;
        epoch.bump();
        self.drops = Drops {
            epoch,
            pictures: std::mem::take(&mut self.drops.pictures),
            picture_in_flight: self.drops.picture_in_flight,
            ..Drops::default()
        };
        self.publish_drops();
    }

    pub(crate) fn publish_drops(&self) {
        self.bus.publish(Update::Drops(self.drops.view()));
    }

    pub(crate) fn on_drops_read(
        &mut self,
        epoch: Generation,
        result: Result<Vec<AccountDrop>, String>,
    ) {
        if epoch != self.drops.epoch {
            return;
        }
        self.drops.reading = false;
        match result {
            Ok(list) => {
                let changed = self.drops.update(list, Instant::now());
                if self.claim_finished_drops() || changed {
                    self.publish_drops();
                }
                self.fetch_drop_picture();
            }
            Err(error) => {
                tracing::info!(target: "drops", "reading the drops failed: {error}");
                self.drops.read_after(RETRY_AFTER);
            }
        }
    }

    /// Downloads one missing picture at a time; its answer starts the next.
    fn fetch_drop_picture(&mut self) {
        if self.drops.picture_in_flight {
            return;
        }
        let Some(url) = self.drops.missing_picture() else {
            return;
        };
        self.drops.picture_in_flight = true;
        let client = Rc::clone(&self.client);
        self.spawn_job(async move {
            let picture = crate::avatar::ensure(&client, &url).await;
            JobDone::DropPictureCached(url, picture)
        });
    }

    pub(crate) fn on_drop_picture_cached(&mut self, url: String, picture: Option<u128>) {
        self.drops.picture_in_flight = false;
        self.drops.pictures.insert(url, picture);
        if picture.is_some() {
            self.publish_drops();
        }
        self.fetch_drop_picture();
    }

    /// A `user-drop-events` push. The other kinds on this topic are about
    /// rewards already handed out.
    pub(crate) fn on_drop_event(&mut self, pubsub: &Value) {
        let kind = str_field(pubsub, &["type"]).unwrap_or_default();
        if !matches!(kind, "drop-progress" | "drop-claim") {
            return;
        }
        let fields = push_fields(pubsub);
        let instance = str_field(fields, &["drop_instance_id"]).filter(|id| !id.is_empty());
        let minutes = num_field(fields, &["current_progress_min"]).map(crate::watchpoints::as_u32);
        let known = str_field(fields, &["drop_id"])
            .and_then(parse_uuid)
            .and_then(|id| self.drops.find(id));
        let Some(drop) = known else {
            self.drops.read_after(SETTLE);
            return;
        };
        if kind == "drop-claim" {
            drop.ready = true;
            if let Some(instance) = instance {
                instance.clone_into(&mut drop.instance);
            }
        } else if let (Some(minutes), DropGoal::Minutes(_)) = (minutes, drop.goal) {
            drop.progress = minutes;
        }
        let finished = drop.progress >= drop.goal.amount();
        if kind == "drop-claim" || finished {
            self.drops.read_after(SETTLE);
        }
        if let Some(list) = &mut self.drops.list {
            sort(list);
        }
        self.claim_finished_drops();
        self.publish_drops();
    }

    /// Claims what is finished, if the user wants that. Returns whether any
    /// claim was sent; the caller publishes.
    pub(crate) fn claim_finished_drops(&mut self) -> bool {
        if !self.config.claim_drops {
            return false;
        }
        let mut sent = false;
        for id in self.drops.due_claims(Instant::now()) {
            sent |= self.send_claim(id).is_ok();
        }
        sent
    }

    pub(crate) fn claim_drop(&mut self, id: u128) -> Result<(), RpcError> {
        self.send_claim(id)?;
        self.publish_drops();
        Ok(())
    }

    fn send_claim(&mut self, id: u128) -> Result<(), RpcError> {
        let who = self
            .drops_credential()
            .ok_or_else(|| RpcError::BadRequest("Log in to claim drops".to_owned()))?;
        let drop = self.drops.find(id).ok_or(RpcError::NotFound)?;
        if !drop.ready {
            return Err(RpcError::BadRequest(
                "This drop is not finished yet".to_owned(),
            ));
        }
        let instance = drop.instance.clone();
        if !self.drops.claiming.add(id) {
            return Ok(());
        }
        let client = Rc::clone(&self.client);
        let epoch = self.drops.epoch;
        self.spawn_job(async move {
            JobDone::DropClaimed(epoch, id, claim(&client, &who, &instance).await)
        });
        Ok(())
    }

    pub(crate) fn on_drop_claimed(
        &mut self,
        epoch: Generation,
        id: u128,
        result: Result<(), String>,
    ) {
        if epoch != self.drops.epoch {
            return;
        }
        self.drops.claiming.drop_item(&id);
        let name = self
            .drops
            .find(id)
            .map_or_else(|| "a drop".to_owned(), |drop| drop.name.clone());
        let refused = &mut self.drops.refused;
        let before = refused.iter().position(|refusal| refusal.drop == id);
        let before = before.map(|index| refused.swap_remove(index));
        match result {
            Ok(()) => {
                self.drops.claimed.push((id, Instant::now()));
                if let Some(list) = &mut self.drops.list {
                    list.retain(|drop| drop.id != id);
                }
                self.bus
                    .log(LogLevel::Info, LogSource::Drops, format!("claimed {name}"));
            }
            Err(reason) => {
                if before.is_none_or(|refusal| refusal.reason != reason) {
                    self.bus.log(
                        LogLevel::Error,
                        LogSource::Drops,
                        format!("claiming {name} failed: {reason}"),
                    );
                }
                self.drops.refused.push(Refusal {
                    drop: id,
                    reason,
                    at: Instant::now(),
                });
            }
        }
        self.publish_drops();
        // The next drop of the campaign unlocks, and a lost answer may have been
        // a claim.
        self.drops.read_after(SETTLE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAMPAIGN: &str = "027ef9f8-bbb7-4e9f-90c6-81f94eea4fd2";
    const FIRST: &str = "0ac352eb-f33e-11ee-900d-0a58a9feac02";
    const SECOND: &str = "1ac352eb-f33e-11ee-900d-0a58a9feac02";

    fn timed(drops: &Value) -> Vec<AccountDrop> {
        let data = json!({ "currentUser": { "id": "7", "inventory": {
            "dropCampaignsInProgress": [{
                "id": CAMPAIGN, "name": "Winter", "endAt": "2027-01-01T06:00:00Z",
                "accountLinkURL": "https://example.test/link",
                "self": { "isAccountConnected": false },
                "game": { "id": "1", "name": "Rust" },
                "timeBasedDrops": drops,
            }],
        }}});
        collect(parse_inventory(&data).unwrap(), None, 7)
    }

    fn timed_drop(id: &str, own: &Value) -> Value {
        json!({
            "id": id, "name": "Watch an hour", "requiredMinutesWatched": 60, "requiredSubs": 0,
            "benefitEdges": [{ "benefit": { "id": "b", "name": "Hat", "imageAssetURL": "https://example.test/h.png" } }],
            "self": own,
        })
    }

    #[test]
    fn a_finished_drop_comes_first_and_a_claimed_one_is_gone() {
        let list = timed(&json!([
            timed_drop(
                FIRST,
                &json!({ "hasPreconditionsMet": true, "currentMinutesWatched": 12, "isClaimed": false, "dropInstanceID": null })
            ),
            timed_drop(
                SECOND,
                &json!({ "hasPreconditionsMet": true, "currentMinutesWatched": 60, "isClaimed": false, "dropInstanceID": "real" })
            ),
            timed_drop(
                CAMPAIGN,
                &json!({ "currentMinutesWatched": 60, "isClaimed": true, "dropInstanceID": "old" })
            ),
        ]));
        let [ready, going] = list.as_slice() else {
            panic!("two drops: {list:?}");
        };
        assert!(ready.ready && !going.ready);
        assert_eq!(ready.instance, "real");
        assert_eq!(going.instance, format!("7#{CAMPAIGN}#{FIRST}"));
        assert_eq!((going.progress, going.goal), (12, DropGoal::Minutes(60)));
        assert_eq!(going.name, "Hat");
        assert_eq!(going.link_url.as_deref(), Some("https://example.test/link"));
    }

    #[test]
    fn a_full_drop_behind_an_unclaimed_one_stays_locked() {
        let own = json!({ "hasPreconditionsMet": false, "currentMinutesWatched": 60, "isClaimed": false });
        let list = timed(&json!([timed_drop(FIRST, &own)]));
        assert!(list[0].locked && !list[0].ready);
    }

    #[test]
    fn a_reward_campaign_lists_only_what_was_started() {
        let group = |id: &str, status: &str, subs: u32| {
            json!({
                "id": id, "name": "Great Ball",
                "progressCriteria": { "requirements": { "minutesWatched": null, "subs": 2 } },
                "rewards": [{ "name": "Badge", "thumbnailURL": "" }],
                "self": { "status": status, "currentMinutesWatched": null, "currentSubs": subs },
            })
        };
        let data = json!({ "currentUser": { "inventory": { "viewerRewardDropCampaignsInProgress": [{
            "id": CAMPAIGN, "name": "Holiday", "endAt": null,
            "rewardGroups": [
                group(FIRST, "IN_PROGRESS", 0),
                group(SECOND, "CLAIMABLE", 2),
                group(CAMPAIGN, "SOMETHING_NEW", 2),
            ],
        }]}}});
        let list = collect(None, parse_inventory(&data).unwrap(), 7);
        let [ready] = list.as_slice() else {
            panic!("one drop: {list:?}");
        };
        assert!(ready.ready);
        assert_eq!(ready.goal, DropGoal::Subs(2));
        assert_eq!(ready.instance, format!("7#{CAMPAIGN}#{SECOND}"));
        assert_eq!(ready.picture_url, None);
    }

    #[test]
    fn a_refused_claim_waits_and_a_claimed_drop_stays_gone() {
        let list = |linked: bool| {
            let own = json!({ "currentMinutesWatched": 60, "dropInstanceID": "real" });
            let mut list = timed(&json!([timed_drop(FIRST, &own)]));
            if linked {
                list[0].link_url = None;
            }
            list
        };
        let now = Instant::now();
        let mut drops = Drops::default();
        assert!(drops.update(list(false), now));
        let id = parse_uuid(FIRST).unwrap();
        assert_eq!(drops.due_claims(now), [id]);

        let refusal = Refusal {
            drop: id,
            reason: "Link your game account first".to_owned(),
            at: now,
        };
        drops.refused.push(refusal);
        assert!(!drops.update(list(false), now));
        assert_eq!(drops.due_claims(now), [] as [u128; 0]);
        assert_eq!(drops.due_claims(now + RECLAIM_AFTER), [id]);
        drops.update(list(true), now);
        assert_eq!(drops.due_claims(now), [id], "linking the account is news");

        drops.claimed.push((id, now));
        drops.update(list(true), now);
        assert_eq!(drops.due_claims(now), [] as [u128; 0], "the read was stale");
        drops.update(list(true), now + CLAIM_LAG);
        assert_eq!(drops.due_claims(now), [id]);
    }

    #[test]
    fn an_answer_for_nobody_is_a_failed_read() {
        let data = json!({ "currentUser": null });
        assert!(parse_inventory::<TimedInventory>(&data).is_err());
    }

    #[test]
    fn a_claim_counts_only_when_twitch_says_so() {
        let answer =
            |status: &str| json!({ "claimDropRewards": { "status": status, "error": null } });
        assert_eq!(parse_claim(&answer("ELIGIBLE_FOR_ALL")), Ok(()));
        assert_eq!(
            parse_claim(&answer("DROP_INSTANCE_ALREADY_CLAIMED")),
            Ok(())
        );
        assert!(parse_claim(&answer("EXPIRED")).is_err());
        assert!(parse_claim(&json!({ "claimDropRewards": null })).is_err());
        let unlinked = json!({ "claimDropRewards": {
            "status": null, "error": { "code": "ACCOUNT_LINK_REQUIRED", "message": "" },
        }});
        assert_eq!(
            parse_claim(&unlinked),
            Err("Link your game account first".to_owned())
        );
    }
}
