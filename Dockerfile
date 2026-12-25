FROM rust:1-bookworm AS builder

WORKDIR /app

# Build the dependencies on their own first, so they're cached until Cargo.toml changes
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo "fn main() {}" > src/main.rs \
    && cargo build --release --locked \
    && rm -r src

COPY migrations ./migrations
COPY src ./src
# Make sure cargo notices that main.rs changed
RUN touch src/main.rs && cargo build --release --locked


FROM debian:bookworm
ARG APP=/usr/src/app

RUN apt-get update \
    && apt-get install -y ca-certificates tzdata libpq5 \
    && rm -rf /var/lib/apt/lists/*

EXPOSE 8000

ENV TZ=Etc/UTC \
    APP_USER=appuser

RUN groupadd $APP_USER \
    && useradd -g $APP_USER $APP_USER \
    && mkdir -p ${APP}

COPY --from=builder /app/target/release/bluenotify_server ${APP}/bluenotify_server

RUN chown -R $APP_USER:$APP_USER ${APP}

USER $APP_USER
WORKDIR ${APP}

CMD ["./bluenotify_server"]
