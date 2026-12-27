#!/usr/bin/env bash
# All-in-one runtime: postgres + backend + cloudflared + backup loop.
# Designed for rootless one-slot container hosts: every byte of mutable state
# under $DATA_DIR, one exposed port (the backend), ingress via cloudflare tunnel.
set -euo pipefail

DATA_DIR="${DATA_DIR:-/data}"
PGBIN="$(ls -d /usr/lib/postgresql/*/bin 2>/dev/null | sort -V | tail -1)"
PGDATA="$DATA_DIR/pg"
PGPORT=5432
DBNAME=plus
DBUSER=plus
ENVDIR="$DATA_DIR/env"

log() { echo "[entrypoint] $*"; }

[ -n "$PGBIN" ] || { log "no postgres binaries found"; exit 1; }
mkdir -p "$DATA_DIR" "$ENVDIR"

# --- identity: postgres refuses root; pick an unprivileged user to run it ---
run_as_pg() {
	if [ "$(id -u)" = "0" ]; then
		su -s /bin/bash postgres -c "$*"
	else
		bash -c "$*"
	fi
}

if [ "$(id -u)" = "0" ]; then
	mkdir -p "$PGDATA"
	chown -R postgres:postgres "$PGDATA" "$ENVDIR" 2>/dev/null || true
fi

# --- first boot: initialize the cluster ---
if [ ! -s "$PGDATA/PG_VERSION" ]; then
	log "initializing postgres cluster in $PGDATA"
	run_as_pg "$PGBIN/initdb -D '$PGDATA' -U $DBUSER --auth-local=trust --auth-host=trust --encoding=UTF8 --no-instructions"
	# inside-container only: never listens beyond localhost
	echo "listen_addresses = '127.0.0.1'" >> "$PGDATA/postgresql.conf"
	# tuned small: this box is tiny on purpose
	cat >> "$PGDATA/postgresql.conf" <<'EOF'
shared_buffers = 64MB
work_mem = 4MB
maintenance_work_mem = 32MB
effective_cache_size = 256MB
max_connections = 50
EOF
	chown postgres:postgres "$PGDATA/postgresql.conf" 2>/dev/null || true
fi

# --- start postgres ---
log "starting postgres"
run_as_pg "$PGBIN/pg_ctl -D '$PGDATA' -l '$DATA_DIR/postgres.log' -w -t 60 start"
for i in $(seq 1 30); do
	"$PGBIN/pg_isready" -h 127.0.0.1 -p $PGPORT -q && break
	sleep 1
done
"$PGBIN/pg_isready" -h 127.0.0.1 -p $PGPORT -q || { log "postgres never came up"; tail -20 "$DATA_DIR/postgres.log" 2>/dev/null; exit 1; }

if ! "$PGBIN/psql" -h 127.0.0.1 -U "$DBUSER" -d postgres -tAc "SELECT 1 FROM pg_database WHERE datname='$DBNAME'" | grep -q 1; then
	log "creating database $DBNAME"
	"$PGBIN/psql" -h 127.0.0.1 -U "$DBUSER" -d postgres -c "CREATE DATABASE $DBNAME"
fi

# --- secrets: generate once, persist across restarts/redeploys ---
persist_secret() {
	local name="$1" file="$ENVDIR/$2"
	if [ -z "${!name:-}" ] && [ -s "$file" ]; then
		export "$name=$(cat "$file")"
	elif [ -z "${!name:-}" ]; then
		local value
		value="$(head -c 32 /dev/urandom | base64 | tr -d '\n')"
		printf '%s' "$value" > "$file"
		export "$name=$value"
		log "generated $name (persisted in $file)"
	fi
}
persist_secret TOKEN_KEY token_key
persist_secret LINK_HASH_SALT link_hash_salt
# ed25519 seed for ReoLauncher server-join tickets. persisted like the login key:
# rotating it only invalidates launcher join credentials, never accounts.
persist_secret JOIN_AUTH_SEED join_auth_seed
# chat messages are encrypted at rest (aes-256-gcm). key format upstream expects:
# comma-separated id:base64 pairs plus the active id. generated once, persisted here —
# losing it only makes old messages unreadable, it never locks anyone out.
if [ -z "${MESSAGE_ENCRYPTION_KEYS:-}" ]; then
	persist_secret MESSAGE_ENCRYPTION_KEY_RAW message_encryption_key
	export MESSAGE_ENCRYPTION_KEYS="reo1:${MESSAGE_ENCRYPTION_KEY_RAW}"
	export MESSAGE_ENCRYPTION_KEY_ID="${MESSAGE_ENCRYPTION_KEY_ID:-reo1}"
fi

# --- backend env defaults ---
export DATABASE_URL="${DATABASE_URL:-postgres://$DBUSER@127.0.0.1:$PGPORT/$DBNAME}"
export BIND_ADDR="${BIND_ADDR:-${BACKEND_BIND:-0.0.0.0:8080}}"
export RUST_LOG="${RUST_LOG:-info,sqlx=warn,sea_orm=warn}"
# paynow is inert in this deployment: cosmetics are free, checkout never runs.
# the keys are boot-required upstream, so they get dummies here.
export PAYNOW_API_KEY="${PAYNOW_API_KEY:-unused}"
export PAYNOW_STORE_ID="${PAYNOW_STORE_ID:-unused}"
export PAYNOW_WEBHOOK_SECRET="${PAYNOW_WEBHOOK_SECRET:-unused}"
export PAYNOW_RETURN_URL="${PAYNOW_RETURN_URL:-https://example.com/return}"
export PAYNOW_CANCEL_URL="${PAYNOW_CANCEL_URL:-https://example.com/cancel}"
# s3: asset storage. until a real bucket exists these are inert placeholders —
# cosmetic cover art breaks without them, chat/friends don't care.
export S3_BUCKET_NAME="${S3_BUCKET_NAME:-unused}"
export S3_BUCKET_REGION="${S3_BUCKET_REGION:-auto}"
export S3_BUCKET_ENDPOINT="${S3_BUCKET_ENDPOINT:-http://127.0.0.1:9}"
export S3_PUBLIC_URL="${S3_PUBLIC_URL:-http://127.0.0.1:9/unused}"
export AWS_ACCESS_KEY_ID="${AWS_ACCESS_KEY_ID:-unused}"
export AWS_SECRET_ACCESS_KEY="${AWS_SECRET_ACCESS_KEY:-unused}"

# --- cloudflared: the front door ---
# Two modes, first one wins:
#   CLOUDFLARED_CREDENTIALS + TUNNEL_ID + TUNNEL_HOSTNAME — locally-managed
#     tunnel, ingress baked here. fully self-contained in the container.
#   TUNNEL_TOKEN — remotely-managed tunnel, ingress lives in the dashboard.
TUNNEL_PID=""
BACKEND_PORT="${BIND_ADDR##*:}"
if [ -n "${CLOUDFLARED_CREDENTIALS:-}" ] && [ -n "${TUNNEL_ID:-}" ] && [ -n "${TUNNEL_HOSTNAME:-}" ]; then
	log "starting cloudflared tunnel (local config) for $TUNNEL_HOSTNAME"
	mkdir -p "$DATA_DIR/cloudflared"
	printf '%s' "$CLOUDFLARED_CREDENTIALS" > "$DATA_DIR/cloudflared/credentials.json"
	chmod 600 "$DATA_DIR/cloudflared/credentials.json"
	STATUS_HOSTNAME="status.${TUNNEL_HOSTNAME#plus.}"
	cat > "$DATA_DIR/cloudflared/config.yml" <<EOF
tunnel: ${TUNNEL_ID}
credentials-file: ${DATA_DIR}/cloudflared/credentials.json
protocol: http2
ingress:
  - hostname: ${TUNNEL_HOSTNAME}
    service: http://127.0.0.1:${BACKEND_PORT:-8080}
  - hostname: ${STATUS_HOSTNAME}
    service: http://127.0.0.1:8090
  - service: http_status:404
EOF
	cloudflared tunnel --no-autoupdate --config "$DATA_DIR/cloudflared/config.yml" run \
		> "$DATA_DIR/cloudflared.log" 2>&1 &
	TUNNEL_PID=$!
elif [ -n "${TUNNEL_TOKEN:-}" ]; then
	log "starting cloudflared tunnel (dashboard-managed)"
	cloudflared tunnel --no-autoupdate --protocol http2 run --token "$TUNNEL_TOKEN" \
		> "$DATA_DIR/cloudflared.log" 2>&1 &
	TUNNEL_PID=$!
else
	log "no tunnel credentials — no ingress (backend still listens on $BIND_ADDR)"
fi

# --- backup loop: pg_dump every interval, ship off-box, prune local copies ---
backup_once() {
	local stamp file
	stamp="$(date -u +%Y%m%dT%H%M%SZ)"
	file="$DATA_DIR/backups/plus-$stamp.dump"
	mkdir -p "$DATA_DIR/backups"
	if ! "$PGBIN/pg_dump" -h 127.0.0.1 -U "$DBUSER" -Fc "$DBNAME" > "$file" 2>/dev/null; then
		log "pg_dump failed"
		rm -f "$file"
		return 1
	fi
	if [ -z "${BACKUP_REMOTE:-}" ]; then
		return 0
	fi
	# BACKUP_REMOTE's prefix picks the backend: ":b2:bucket" uses backblaze's
	# native api (B2_ACCOUNT_ID/B2_APPLICATION_KEY — note backblaze master
	# keys work ONLY on the native api, not s3), ":s3:bucket" uses the s3
	# flags. rclone ignores backend flags for backends not in use.
	if rclone copyto "$file" "$BACKUP_REMOTE/plus-$stamp.dump" --config /dev/null \
		--b2-account "${B2_ACCOUNT_ID:-}" --b2-key "${B2_APPLICATION_KEY:-}" \
		--s3-provider Other --s3-access-key-id "${AWS_ACCESS_KEY_ID:-}" \
		--s3-secret-access-key "${AWS_SECRET_ACCESS_KEY:-}" \
		--s3-endpoint "${BACKUP_S3_ENDPOINT:-${S3_BUCKET_ENDPOINT:-}}" \
		--s3-region "${BACKUP_S3_REGION:-auto}" \
		> "$DATA_DIR/backup.last.log" 2>&1; then
		log "backup shipped: plus-$stamp.dump"
		cat "$DATA_DIR/backup.last.log" >> "$DATA_DIR/backup.log"
	else
		# failure detail goes to the console: backup.log lives on the volume
		# where nobody reads it, the altare console is where eyes are.
		log "backup upload FAILED (local copy kept) — rclone said:"
		tail -5 "$DATA_DIR/backup.last.log" | sed 's/^/[backup] /' || true
		cat "$DATA_DIR/backup.last.log" >> "$DATA_DIR/backup.log"
		ls -1t "$DATA_DIR"/backups/plus-*.dump 2>/dev/null | tail -n +4 | xargs -r rm -f
		return 1
	fi
	ls -1t "$DATA_DIR"/backups/plus-*.dump 2>/dev/null | tail -n +4 | xargs -r rm -f
	return 0
}
if [ -n "${BACKUP_REMOTE:-}" ]; then
	(
		sleep 120   # let the service settle before the first dump
		while true; do
			# failures retry quickly instead of waiting a whole interval —
			# a transient network hiccup shouldn't cost 6 hours of coverage.
			if backup_once; then
				sleep "${BACKUP_INTERVAL:-21600}"
			else
				log "backup retry in 15 minutes"
				sleep 900
			fi
		done
	) &
	BACKUP_PID=$!
else
	BACKUP_PID=""
	log "BACKUP_REMOTE unset — no automatic backups. set it or accept total loss."
fi

# --- teardown: backend first, then the database, clean always ---
shutdown() {
	log "shutting down"
	[ -n "${BACKEND_PID:-}" ] && kill "$BACKEND_PID" 2>/dev/null || true
	[ -n "$TUNNEL_PID" ] && kill "$TUNNEL_PID" 2>/dev/null || true
	[ -n "${BACKUP_PID:-}" ] && kill "$BACKUP_PID" 2>/dev/null || true
	wait "${BACKEND_PID:-}" 2>/dev/null || true
	run_as_pg "$PGBIN/pg_ctl -D '$PGDATA' -m fast -w stop" || true
	exit 0
}
trap shutdown TERM INT

# --- the backend itself ---
# --- status endpoint: the launcher probes status.<domain>/index.json for ---
# {"data":{"attributes":{"aggregate_state":"operational"}}}. static file served
# by rclone; truthful by construction — if this container dies the probe fails
# with it and the launcher banner is correct.
mkdir -p "$DATA_DIR/status-site"
printf '%s' '{"data":{"attributes":{"aggregate_state":"operational"}}}' > "$DATA_DIR/status-site/index.json"
rclone serve http "$DATA_DIR/status-site" --addr 127.0.0.1:8090 --read-only 	>> "$DATA_DIR/rclone-status.log" 2>&1 &

# --- catalog seed: upstream's public catalog, mirrored metadata, all free ---
# the schema only exists after the backend's first migration run, so this
# waits for it in the background. the sql is idempotent; once per boot.
SEED_FILE="/usr/local/share/plus-backend/seed-catalog.sql"
if [ -f "$SEED_FILE" ]; then
	(
		for _ in $(seq 1 60); do
			if "$PGBIN/psql" -h 127.0.0.1 -U "$DBUSER" -d "$DBNAME" -tAc 				"SELECT 1 FROM cosmetic LIMIT 1" >/dev/null 2>&1; then
				if "$PGBIN/psql" -h 127.0.0.1 -U "$DBUSER" -d "$DBNAME" -q 					-f "$SEED_FILE" >/dev/null 2>&1; then
					log "catalog seed applied"
				else
					log "catalog seed FAILED — check sql"
				fi
				exit 0
			fi
			sleep 5
		done
		log "catalog seed skipped — schema never appeared"
	) &
fi

log "starting plus-backend on $BIND_ADDR"
plus-backend serve > >(tee -a "$DATA_DIR/backend.log") 2>&1 &
BACKEND_PID=$!
wait "$BACKEND_PID"
EXIT_CODE=$?
log "backend exited with $EXIT_CODE"
shutdown
