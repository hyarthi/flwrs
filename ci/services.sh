#!/usr/bin/env bash
# The servers the tests can run against (databases, brokers, object store
# emulators), as throwaway containers: in CI and on a developer's machine.
#
#   ci/services.sh up postgres nats …   start them, wait until they answer
#   ci/services.sh env postgres nats …  print the FLWRS_TEST_* variables
#   ci/services.sh down                 remove every container this made
#
# Services: postgres mysql mariadb redis nats kafka azurite gcs, or `all`.
# Locally:  ci/services.sh up all && eval "$(ci/services.sh env all)"
#
# Runs on docker or podman (ENGINE names one). The containers are called
# flwrs-ci-<service>, keep nothing, and listen on 127.0.0.1 only.
set -euo pipefail

ALL="postgres mysql mariadb redis nats kafka azurite gcs"
ENGINE=${ENGINE:-$(command -v docker || command -v podman || true)}
ROOT=$(cd "$(dirname "$0")/.." && pwd)
CERTS=${FLWRS_CI_CERTS:-$ROOT/target/ci-certs}

usage() { sed -n '2,14s/^# \{0,1\}//p' "$0"; exit 2; }

# `run <service> <host port>:<port> <run options…> -- <image and command…>`
run() {
    local name=flwrs-ci-$1 port=$2 options=()
    shift 2
    while [ "$1" != -- ]; do options+=("$1"); shift; done
    shift
    "$ENGINE" rm -fv "$name" >/dev/null 2>&1 || true
    "$ENGINE" run -d --name "$name" -p "127.0.0.1:$port" ${options[@]+"${options[@]}"} "$@" >/dev/null
}

# A CA and a server certificate for 127.0.0.1, for the databases' TLS tests.
certs() {
    [ -s "$CERTS/server.crt" ] && return
    mkdir -p "$CERTS"
    (
        cd "$CERTS"
        openssl req -x509 -newkey rsa:2048 -nodes -days 30 -subj "/CN=flwrs test CA" \
            -addext "basicConstraints=critical,CA:TRUE" -keyout ca.key -out ca.crt
        openssl req -newkey rsa:2048 -nodes -subj "/CN=127.0.0.1" -keyout server.key -out server.csr
        printf 'subjectAltName=IP:127.0.0.1,DNS:localhost\nbasicConstraints=CA:FALSE\n' >server.ext
        openssl x509 -req -in server.csr -CA ca.crt -CAkey ca.key -CAcreateserial -days 30 \
            -extfile server.ext -out server.crt
        # Test keys: the servers' own users have to read them.
        chmod 644 server.key
    ) 2>"$CERTS/openssl.log" || { cat "$CERTS/openssl.log" >&2; exit 1; }
}

start() {
    case $1 in
    postgres)
        certs
        # Its key must be its own user's and private: copied first.
        run postgres 56432:5432 -e POSTGRES_USER=flwrs -e POSTGRES_PASSWORD=flwrs -v "$CERTS:/certs:ro" \
            --entrypoint bash -- docker.io/library/postgres:17 -c '
                install -o postgres -m 600 /certs/server.key /var/lib/postgresql/server.key
                exec docker-entrypoint.sh postgres -c wal_level=logical -c max_connections=500 \
                    -c max_replication_slots=50 -c max_wal_senders=50 \
                    -c ssl=on -c ssl_cert_file=/certs/server.crt -c ssl_key_file=/var/lib/postgresql/server.key'
        ;;
    mysql)
        certs
        run mysql 56306:3306 -e MYSQL_ROOT_PASSWORD=flwrs -e MYSQL_DATABASE=flwrs -v "$CERTS:/certs:ro" \
            -- docker.io/library/mysql:8.4 --max-connections=1000 --binlog-row-metadata=FULL \
            --gtid-mode=ON --enforce-gtid-consistency=ON \
            --ssl-ca=/certs/ca.crt --ssl-cert=/certs/server.crt --ssl-key=/certs/server.key
        ;;
    mariadb)
        certs
        run mariadb 56307:3306 -e MARIADB_ROOT_PASSWORD=flwrs -e MARIADB_DATABASE=flwrs -v "$CERTS:/certs:ro" \
            -- docker.io/library/mariadb:11.4 --max-connections=1000 --server-id=1 \
            --log-bin --binlog-format=ROW --binlog-row-metadata=FULL \
            --ssl-ca=/certs/ca.crt --ssl-cert=/certs/server.crt --ssl-key=/certs/server.key
        ;;
    redis) run redis 56379:6379 -- docker.io/library/redis:8 ;;
    nats) run nats 56222:4222 -- docker.io/library/nats:2 -js ;;
    kafka)
        # It has to listen inside on the port it advertises.
        run kafka 56092:56092 \
            -e KAFKA_NODE_ID=1 -e KAFKA_PROCESS_ROLES=broker,controller \
            -e KAFKA_LISTENERS=PLAINTEXT://:56092,CONTROLLER://:9093 \
            -e KAFKA_ADVERTISED_LISTENERS=PLAINTEXT://127.0.0.1:56092 \
            -e KAFKA_LISTENER_SECURITY_PROTOCOL_MAP=CONTROLLER:PLAINTEXT,PLAINTEXT:PLAINTEXT \
            -e KAFKA_CONTROLLER_LISTENER_NAMES=CONTROLLER -e KAFKA_CONTROLLER_QUORUM_VOTERS=1@localhost:9093 \
            -e KAFKA_OFFSETS_TOPIC_REPLICATION_FACTOR=1 -e KAFKA_DEFAULT_REPLICATION_FACTOR=1 \
            -e KAFKA_MIN_INSYNC_REPLICAS=1 -e KAFKA_GROUP_INITIAL_REBALANCE_DELAY_MS=0 \
            -e KAFKA_TRANSACTION_STATE_LOG_REPLICATION_FACTOR=1 -e KAFKA_TRANSACTION_STATE_LOG_MIN_ISR=1 \
            -e KAFKA_SHARE_COORDINATOR_STATE_TOPIC_REPLICATION_FACTOR=1 \
            -e KAFKA_SHARE_COORDINATOR_STATE_TOPIC_MIN_ISR=1 \
            -- docker.io/apache/kafka:4.2.0
        ;;
    azurite)
        run azurite 56100:10000 -- mcr.microsoft.com/azure-storage/azurite:latest \
            azurite-blob --blobHost 0.0.0.0 --skipApiVersionCheck --loose
        ;;
    gcs)
        run gcs 56443:4443 -- docker.io/fsouza/fake-gcs-server:latest \
            -scheme http -port 4443 -public-host 127.0.0.1:56443
        ;;
    esac
}

# Whether it takes work. The databases' images start a first server for
# their own set-up, without TCP: asked over TCP.
answers() {
    local in="$ENGINE exec flwrs-ci-$1"
    case $1 in
    postgres) $in pg_isready -h 127.0.0.1 -U flwrs ;;
    mysql) $in mysqladmin -h 127.0.0.1 -uroot -pflwrs ping ;;
    mariadb) $in mariadb-admin -h 127.0.0.1 -uroot -pflwrs ping ;;
    redis) $in redis-cli ping ;;
    nats) (exec 3<>/dev/tcp/127.0.0.1/56222) ;;
    kafka) $in /opt/kafka/bin/kafka-topics.sh --bootstrap-server 127.0.0.1:56092 --list ;;
    azurite) curl -s -o /dev/null http://127.0.0.1:56100/ ;;
    gcs) curl -sf -o /dev/null http://127.0.0.1:56443/storage/v1/b ;;
    esac >/dev/null 2>&1
}

wait_for() {
    local deadline=$((SECONDS + 120))
    until answers "$1"; do
        if [ $SECONDS -ge $deadline ]; then
            echo "$1 didn't answer within 2 minutes; its log:" >&2
            "$ENGINE" logs --tail 40 "flwrs-ci-$1" >&2
            exit 1
        fi
        sleep 1
    done
    echo "$1 is ready" >&2
}

variables() {
    case $1 in
    postgres)
        echo "FLWRS_TEST_POSTGRES=postgres://flwrs:flwrs@127.0.0.1:56432/flwrs"
        echo "FLWRS_TEST_POSTGRES_CA=$CERTS/ca.crt"
        ;;
    mysql)
        echo "FLWRS_TEST_MYSQL=mysql://root:flwrs@127.0.0.1:56306/flwrs"
        echo "FLWRS_TEST_MYSQL_CA=$CERTS/ca.crt"
        ;;
    mariadb)
        echo "FLWRS_TEST_MARIADB=mysql://root:flwrs@127.0.0.1:56307/flwrs"
        echo "FLWRS_TEST_MYSQL_CA=$CERTS/ca.crt"
        ;;
    redis) echo "FLWRS_TEST_REDIS=redis://127.0.0.1:56379" ;;
    nats) echo "FLWRS_TEST_NATS=nats://127.0.0.1:56222" ;;
    kafka) echo "FLWRS_TEST_KAFKA=127.0.0.1:56092" ;;
    azurite) echo "FLWRS_TEST_AZURITE=http://127.0.0.1:56100/devstoreaccount1" ;;
    gcs) echo "FLWRS_TEST_GCS=http://127.0.0.1:56443" ;;
    esac
}

[ $# -ge 1 ] || usage
command=$1
shift
[ "${1:-}" = all ] && set -- $ALL
for s in "$@"; do
    case " $ALL " in *" $s "*) ;; *) echo "unknown service '$s' (one of: $ALL)" >&2; exit 2 ;; esac
done
case $command in
up)
    [ -n "$ENGINE" ] || { echo "needs docker or podman" >&2; exit 1; }
    [ $# -ge 1 ] || usage
    for s in "$@"; do start "$s"; done
    for s in "$@"; do wait_for "$s"; done
    ;;
# `export` lines for a shell; plain ones in a GitHub job, for $GITHUB_ENV.
env)
    prefix="export "
    [ -z "${GITHUB_ACTIONS:-}" ] || prefix=
    for s in "$@"; do variables "$s"; done | sort -u | while read -r line; do echo "$prefix$line"; done
    ;;
down) for s in $ALL; do "$ENGINE" rm -fv "flwrs-ci-$s" >/dev/null 2>&1 || true; done ;;
*) usage ;;
esac
