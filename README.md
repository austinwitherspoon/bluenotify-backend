# BlueNotify Backend Server

This is the server used to run my app BlueNotify's notification system.

Currently written in Rust. Previously this was built in python, but I ran into issues trying to run it
on affordable servers, so I took the opportunity to rewrite it and hopefully make it more robust.

## Architecture

Everything runs in two containers: Postgres, and a single server process with two threads.

### Web thread (`src/web`)
Serves the API used by the app to update settings and read the notification history. It also serves
`/metrics` for the whole process.

### Worker thread (`src/worker`)
Listens to the Bluesky Jetstream for posts from users we're interested in, works out which users to
notify, and then sends the messages via FCM. When the web thread changes any settings it wakes up the
worker to reload the list of watched users.

The worker can be stopped at any point without losing or repeating notifications:
- The position in the Jetstream is saved to `jetstream_checkpoints` once a minute and on shutdown. On
  startup, it continues reading from there.
- Posts from watched users are stored in `post_queue` when they're received, and marked as completed
  right before their notifications are sent. Unfinished posts are picked up again on startup, and posts
  that are already in the queue are ignored if the Jetstream sends them again. A post that fails is
  retried every 5 minutes, until it's 2 hours old.

It also runs a small internal server for maintenance, which should not be exposed to the internet:
- `/rescan/{did}` updates who that user follows
- `/rescan_missing` does the same for all users we don't have any follows for

If either thread stops, the whole process exits so it can be restarted.

## Configuration

| Variable | Description |
| --- | --- |
| `DATABASE_URL` | Postgres URL. Required. |
| `BIND_WEB` | Address of the web API, `0.0.0.0:8004` by default |
| `BIND_ADMIN` | Address of the internal server, `0.0.0.0:8002` by default |
| `TRUSTED_PROXIES` | How many reverse proxies are in front of the web API, `1` by default. Used to find the client's address for rate limiting: too low and all clients share one limit, too high and they can avoid it. Use `0` if there is none. |
| `MOCK` | Set to `true` to not send any notifications |
| `RUST_LOG` | Log filter, `info` by default |
| `SENTRY_DSN` | Report errors to Sentry |
| `LOKI_URL`, `ENVIRONMENT` | Send logs to Loki, labelled with the environment |

Unless `MOCK` is enabled, the Google Cloud service account used for FCM has to be saved to `cert.json`.

## Development

Run the server using `cargo run`, or use `docker compose up` to start it together with Postgres.
Database migrations are applied on startup.

Tests which need a database are skipped unless `TEST_DATABASE_URL` points to a Postgres server they can
create temporary databases on:

```sh
docker run --rm -e POSTGRES_PASSWORD=test -p 5432:5432 postgres:17
TEST_DATABASE_URL=postgres://postgres:test@localhost:5432/postgres cargo test
```
