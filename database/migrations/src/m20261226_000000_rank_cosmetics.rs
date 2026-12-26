use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

/// Ranks are keyed by Minecraft uuid, so one granted before a player's first
/// login already counts when they show up.
#[async_trait::async_trait]
impl MigrationTrait for Migration {
	async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.get_connection()
			.execute_unprepared(
				"CREATE TABLE IF NOT EXISTS player_rank (
					minecraft_uuid UUID PRIMARY KEY,
					tier SMALLINT NOT NULL
				);
				CREATE TABLE IF NOT EXISTS cosmetic_rank (
					cosmetic_id INTEGER PRIMARY KEY REFERENCES cosmetic(id) ON DELETE CASCADE,
					tier SMALLINT NOT NULL
				);",
			)
			.await?;
		Ok(())
	}

	async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
		manager
			.get_connection()
			.execute_unprepared("DROP TABLE IF EXISTS cosmetic_rank; DROP TABLE IF EXISTS player_rank;")
			.await?;
		Ok(())
	}
}
