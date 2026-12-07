# Autonome : se construit depuis ce seul dossier, sans .env ni secret ; toute la config arrive au démarrage par variables.
FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
RUN cargo build --release --locked

# image vide + binaire statique : quelques Mo, rien d'autre à attaquer ; aucune donnée à garder, donc pas de VOLUME
FROM scratch
COPY --from=build /src/target/release/proxmox-panel /proxmox-panel
USER 65534:65534
ENV ECOUTE=0.0.0.0:8080
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 CMD ["/proxmox-panel", "--sante"]
STOPSIGNAL SIGTERM
ENTRYPOINT ["/proxmox-panel"]
