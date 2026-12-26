//! ReoLauncher fork: mirrors the hosted wardrobe manifest and player ranks into
//! the database, where `may_wear` checks them.

use std::{
	collections::{BTreeMap, HashMap},
	env,
	time::Duration,
};

use entities::{
	asset, cosmetic, cosmetic_allowed_slot,
	prelude::{Asset, Cosmetic, CosmeticAllowedSlot},
	sea_orm_active_enums::{AssetKind, BodySlot, CosmeticType},
};
use sea_orm::{
	ActiveModelTrait as _, ActiveValue::Set, ColumnTrait, ConnectionTrait,
	DatabaseTransaction, DbErr, EntityTrait, QueryFilter, Statement,
	TransactionTrait as _, sea_query::OnConflict,
};
use serde::{Deserialize, de::DeserializeOwned};
use tokio::time::sleep;
use tracing::{info, warn};
use uuid::Uuid;

use super::{may_wear, notify_catalog_updated};
use crate::api::{ApiState, v0::websocket::unequip_revoked};

const DEFAULT_DATA_URL: &str = "https://drako1k.github.io/reo-backend/data/reolauncher";
const DEFAULT_SYNC_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// Marks the assets this sync manages; they are served from their `url`.
const PATH_PREFIX: &str = "reo/";

#[derive(thiserror::Error, Debug)]
enum SyncError {
	#[error("Unable to fetch the data: {0}")]
	Fetch(#[from] reqwest::Error),
	#[error("Unable to query database: {0}")]
	Database(#[from] DbErr),
	#[error("Unable to refresh an asset: {0}")]
	Asset(#[from] crate::api::state::AssetCacheError),
}

/// Each rank includes everything below it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Rank {
	#[default]
	Default,
	Premium,
	PremiumPlus,
	Owner,
}

impl Rank {
	fn tier(self) -> i16 { self as i16 }
}

#[derive(Debug, Deserialize)]
struct RanksFile {
	ranks: BTreeMap<Uuid, Rank>,
}

#[derive(Debug, Deserialize)]
struct Manifest {
	capes: Vec<Cape>,
}

#[derive(Debug, Deserialize)]
struct Cape {
	/// Relative to the data url, and what identifies the cape between syncs.
	file: String,
	sha256: String,
	name: String,
	description: Option<String>,
	#[serde(default)]
	rank: Rank,
	/// Card artwork; defaults to `covers/<the cape file's name>` next to `file`.
	cover: Option<String>,
}

impl Cape {
	fn storage_path(&self) -> String { format!("{PATH_PREFIX}{}", self.file) }

	/// Carries the hash, so a replaced texture isn't served from old caches.
	fn url(&self, base: &str) -> String {
		format!("{base}/{}?v={}", self.file, self.sha256)
	}

	fn cover_file(&self) -> String {
		self.cover.clone().unwrap_or_else(|| {
			let name = self.file.rsplit('/').next().unwrap_or(&self.file);
			format!("covers/{name}")
		})
	}

	fn cover_storage_path(&self) -> String { format!("{PATH_PREFIX}{}", self.cover_file()) }

	/// The cover derives from the cape texture, so the same hash versions it.
	fn cover_url(&self, base: &str) -> String {
		format!("{base}/{}?v={}", self.cover_file(), self.sha256)
	}
}

pub(in crate::api) fn spawn_rank_sync(state: ApiState) {
	let base = env::var("REO_DATA_URL").unwrap_or_else(|_| DEFAULT_DATA_URL.to_owned());
	let interval = env::var("REO_RANK_SYNC_INTERVAL_SECS")
		.ok()
		.and_then(|value| value.parse().ok())
		.map(Duration::from_secs)
		.unwrap_or(DEFAULT_SYNC_INTERVAL);
	tokio::spawn(async move {
		loop {
			if let Err(error) = sync_capes(&state, &base).await {
				warn!("Unable to sync the wardrobe: {error}");
			}
			if let Err(error) = sync_ranks(&state, &base).await {
				warn!("Unable to sync player ranks: {error}");
			}
			sleep(interval).await;
		}
	});
}

async fn fetch<T: DeserializeOwned>(state: &ApiState, url: String) -> Result<T, SyncError> {
	Ok(state.client.get(url).send().await?.error_for_status()?.json().await?)
}

async fn sync_capes(state: &ApiState, base: &str) -> Result<(), SyncError> {
	let manifest: Manifest = fetch(state, format!("{base}/wardrobe.json")).await?;

	let txn = state.database.begin().await?;
	let mut changed = Vec::new();
	for cape in &manifest.capes {
		if let Some(asset_id) = store_cape(&txn, cape, base).await? {
			changed.push(asset_id);
		}
	}
	let retired = retire_missing(&txn, &manifest).await?;
	txn.commit().await?;

	for &asset_id in &changed {
		state.refresh_asset(asset_id).await?;
	}
	if !changed.is_empty() || retired > 0 {
		info!(changed = changed.len(), retired, "Synced the wardrobe");
		notify_catalog_updated(state);
	}
	Ok(())
}

/// Upserts one image asset served from its url. Returns (id, created-or-url-changed).
async fn store_image(
	txn: &DatabaseTransaction,
	path: String,
	url: String,
	hash: &str,
) -> Result<(i32, bool), DbErr> {
	let stored = Asset::find()
		.filter(asset::Column::StoragePath.eq(&path))
		.one(txn)
		.await?;
	Ok(match stored {
		Some(stored) if stored.url.as_ref() == Some(&url) => (stored.id, false),
		stored => {
			let asset = asset::ActiveModel {
				storage_path: Set(Some(path)),
				url: Set(Some(url)),
				asset_kind: Set(AssetKind::Image),
				content_type: Set(Some("image/png".to_owned())),
				hash: Set(Some(hash.to_owned())),
				..Default::default()
			};
			let id = match stored {
				Some(stored) => {
					asset::ActiveModel { id: Set(stored.id), ..asset }.update(txn).await?.id
				}
				None => asset.insert(txn).await?.id,
			};
			(id, true)
		}
	})
}

/// Returns the cape's asset id when anything about the cape changed.
async fn store_cape(
	txn: &DatabaseTransaction,
	cape: &Cape,
	base: &str,
) -> Result<Option<i32>, DbErr> {
	let (asset_id, asset_changed) =
		store_image(txn, cape.storage_path(), cape.url(base), &cape.sha256).await?;
	let (cover_id, cover_changed) =
		store_image(txn, cape.cover_storage_path(), cape.cover_url(base), &cape.sha256).await?;
	let mut changed = asset_changed || cover_changed;

	let stored = Cosmetic::find()
		.filter(cosmetic::Column::AssetId.eq(asset_id))
		.one(txn)
		.await?;
	let cosmetic_id = match stored {
		Some(stored)
			if stored.enabled
				&& stored.name.as_ref() == Some(&cape.name)
				&& stored.description == cape.description
				&& stored.cover_asset_id == Some(cover_id) =>
		{
			stored.id
		}
		stored => {
			changed = true;
			let cosmetic = cosmetic::ActiveModel {
				r#type: Set(CosmeticType::Cape),
				asset_id: Set(Some(asset_id)),
				cover_asset_id: Set(Some(cover_id)),
				name: Set(Some(cape.name.clone())),
				description: Set(cape.description.clone()),
				enabled: Set(true),
				..Default::default()
			};
			match stored {
				Some(stored) => {
					cosmetic::ActiveModel { id: Set(stored.id), ..cosmetic }.update(txn).await?.id
				}
				None => cosmetic.insert(txn).await?.id,
			}
		}
	};

	CosmeticAllowedSlot::insert(cosmetic_allowed_slot::ActiveModel {
		cosmetic_id: Set(cosmetic_id),
		slot: Set(BodySlot::Cape),
	})
	.on_conflict(OnConflict::new().do_nothing().to_owned())
	.exec_without_returning(txn)
	.await?;

	let ranked = txn
		.execute(Statement::from_sql_and_values(
			txn.get_database_backend(),
			"INSERT INTO cosmetic_rank (cosmetic_id, tier) VALUES ($1, $2) \
			 ON CONFLICT (cosmetic_id) DO UPDATE SET tier = excluded.tier \
			 WHERE cosmetic_rank.tier <> excluded.tier",
			[cosmetic_id.into(), cape.rank.tier().into()],
		))
		.await?;

	Ok((changed || ranked.rows_affected() > 0).then_some(asset_id))
}

/// Hides capes that left the manifest. Their rows stay, so bringing one back
/// keeps its id.
async fn retire_missing(txn: &DatabaseTransaction, manifest: &Manifest) -> Result<u64, DbErr> {
	let kept = manifest.capes.iter().map(Cape::storage_path).collect::<Vec<_>>();
	Ok(txn
		.execute(Statement::from_sql_and_values(
			txn.get_database_backend(),
			"UPDATE cosmetic SET enabled = FALSE FROM asset \
			 WHERE cosmetic.asset_id = asset.id AND cosmetic.enabled \
			 AND starts_with(asset.storage_path, $1) AND asset.storage_path <> ALL($2::text[])",
			[PATH_PREFIX.into(), kept.into()],
		))
		.await?
		.rows_affected())
}

async fn sync_ranks(state: &ApiState, base: &str) -> Result<(), SyncError> {
	let file: RanksFile = fetch(state, format!("{base}/ranks.json")).await?;
	let (players, tiers): (Vec<Uuid>, Vec<i16>) =
		file.ranks.into_iter().map(|(player, rank)| (player, rank.tier())).unzip();

	let txn = state.database.begin().await?;
	let backend = txn.get_database_backend();
	txn.execute(Statement::from_sql_and_values(
		backend,
		"DELETE FROM player_rank WHERE minecraft_uuid <> ALL($1::uuid[])",
		[players.clone().into()],
	))
	.await?;
	txn.execute(Statement::from_sql_and_values(
		backend,
		"INSERT INTO player_rank (minecraft_uuid, tier) \
		 SELECT * FROM unnest($1::uuid[], $2::int2[]) \
		 ON CONFLICT (minecraft_uuid) DO UPDATE SET tier = excluded.tier",
		[players.into(), tiers.into()],
	))
	.await?;
	txn.commit().await?;

	unequip_outranked(state).await
}

/// Takes rank capes off players whose rank no longer covers them.
async fn unequip_outranked(state: &ApiState) -> Result<(), SyncError> {
	let worn = state
		.database
		.query_all(Statement::from_string(
			state.database.get_database_backend(),
			"SELECT u.id, u.minecraft_uuid, e.cosmetic_id FROM player_equipped_cosmetic e \
			 JOIN \"user\" u ON u.id = e.player_id \
			 JOIN cosmetic_rank c ON c.cosmetic_id = e.cosmetic_id \
			 LEFT JOIN player_rank p ON p.minecraft_uuid = u.minecraft_uuid \
			 WHERE c.tier > COALESCE(p.tier, 0)",
		))
		.await?;

	let mut revoked: HashMap<Uuid, Vec<i32>> = HashMap::new();
	for row in worn {
		let (player_id, player, cosmetic_id): (i32, Uuid, i32) =
			(row.try_get_by_index(0)?, row.try_get_by_index(1)?, row.try_get_by_index(2)?);
		// A grant or staff role can still cover it.
		let wearable = Cosmetic::find_by_id(cosmetic_id)
			.filter(may_wear(player_id))
			.one(&state.database)
			.await?;
		if wearable.is_none() {
			revoked.entry(player).or_default().push(cosmetic_id);
		}
	}
	if !revoked.is_empty() {
		info!(players = revoked.len(), "Taking off capes above the wearer's rank");
		unequip_revoked(state, &revoked).await;
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::{Manifest, Rank, RanksFile};

	#[test]
	fn parses_the_bot_ranks() {
		let file: RanksFile = serde_json::from_str(
			r#"{"ranks":{"19578dd0-e2b5-4470-b29c-ecf17028dd14":"owner",
			"a5331404-0e77-440e-8bef-24c071dac1ae":"premiumplus"}}"#,
		)
		.expect("ranks parse");
		let tiers = file.ranks.into_values().map(Rank::tier).collect::<Vec<_>>();
		assert_eq!(tiers, [3, 2]);
	}

	#[test]
	fn capes_without_a_rank_are_free() {
		let manifest: Manifest = serde_json::from_str(
			r#"{"capes":[{"file":"capes/a.png","sha256":"ab","name":"A"}]}"#,
		)
		.expect("manifest parses");
		let cape = &manifest.capes[0];
		assert_eq!(cape.rank.tier(), 0);
		assert_eq!(cape.url("https://x"), "https://x/capes/a.png?v=ab");
		assert_eq!(cape.cover_file(), "covers/a.png");
		assert_eq!(cape.cover_url("https://x"), "https://x/covers/a.png?v=ab");
	}

	#[test]
	fn explicit_covers_win() {
		let manifest: Manifest = serde_json::from_str(
			r#"{"capes":[{"file":"capes/a.png","sha256":"ab","name":"A","cover":"art/a-card.png"}]}"#,
		)
		.expect("manifest parses");
		assert_eq!(manifest.capes[0].cover_url("https://x"), "https://x/art/a-card.png?v=ab");
	}
}
