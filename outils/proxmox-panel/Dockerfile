FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
RUN cargo build --release

# image vide + binaire statique : quelques Mo, rien d'autre à attaquer
FROM scratch
COPY --from=build /src/target/release/proxmox-panel /proxmox-panel
USER 65534
ENV ECOUTE=0.0.0.0:8080
EXPOSE 8080
ENTRYPOINT ["/proxmox-panel"]
