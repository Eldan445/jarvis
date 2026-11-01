# Stage 1: Build the binary
FROM rust:latest AS builder

WORKDIR /app
COPY . .

# Build the release binary
RUN cargo build --release

# Stage 2: Runtime environment
FROM debian:bookworm-slim

WORKDIR /app

# Copy the compiled binary from the builder stage
COPY --from=builder /app/target/release/procedural_compressor /app/procedural_compressor

# Expose the enterprise API port
EXPOSE 8080

# Run the enterprise API server by default
CMD ["./procedural_compressor", "--serve"]