FROM rust:latest AS builder
WORKDIR /app
COPY . .
RUN cargo build --release

FROM debian:bookworm-slim
WORKDIR /app
COPY --from=builder /app/target/release/procedural_compressor /app/procedural_compressor
COPY --from=builder /app/index.html /app/index.html
EXPOSE 8080
CMD ["./procedural_compressor", "--serve"]