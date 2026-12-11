# Python 3.13 on Debian 12, pinned as its multi-architecture index. The
# published Python SDK and its dependencies install from requirements.txt by
# hash, with the patched pip bootstrap (GHSA-6q48-6c7w-9gw2).
FROM mirror.gcr.io/library/python:3.13-slim-bookworm@sha256:f0fa218d5b06f9b9235024fa061cde2cb141f726de52134471053d2d9b5324a3
RUN install -d -o 1000 -g 1000 /e2e
USER 1000:1000
WORKDIR /e2e
COPY --from=ci bootstrap-patched-pip.sh blocked_roots.py /e2e/ci/
COPY requirements.txt /e2e/
RUN python3 -m venv /e2e/venv \
    && sh /e2e/ci/bootstrap-patched-pip.sh /e2e/venv/bin/python \
    && /e2e/venv/bin/python -I -m pip install --no-cache-dir --require-hashes --only-binary=:all: -r /e2e/requirements.txt
COPY worker.py seed.py /e2e/
ENV PYTHONUNBUFFERED=1
ENTRYPOINT ["/e2e/venv/bin/python", "-I"]
