# Go 1.26.12 on Debian 12, pinned as its multi-architecture index. go.sum
# pins the published Go SDK, which has no other module dependencies.
FROM mirror.gcr.io/library/golang:1.26-bookworm@sha256:3b99e9aac875be108f84977411858dff8155b1ee26f154a4c025139f7b3353ff AS build
WORKDIR /src
COPY go.mod go.sum ./
RUN go mod download && go mod verify
COPY main.go ./
RUN CGO_ENABLED=0 go build -trimpath -o /worker .

FROM mirror.gcr.io/library/debian@sha256:734a72b3d6142a71993b4bc580ca01d8ca687f77a2c422d96a961d3376b179bc
COPY --from=build /worker /usr/local/bin/waterline-e2e-go-worker
USER 1000:1000
ENTRYPOINT ["/usr/local/bin/waterline-e2e-go-worker"]
