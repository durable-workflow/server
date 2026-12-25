# Probe image for native-sdk-published-artifacts.sh: the published PHP SDK
# from Packagist, the published Python SDK from PyPI and the published `dw`
# CLI release asset, at exact versions.
# Fixed TLS toolchains (GHSA-6q48-6c7w-9gw2), pinned by version and digest.
FROM composer:2.10.3@sha256:da624c2c705d54e2f5a9bb77a5dc6c7d091711433ebefd7035672e84c2010fee AS composer
FROM python:3.13-slim

ARG PHP_SDK_VERSION
ARG PYTHON_SDK_VERSION
ARG CLI_VERSION
COPY bootstrap-patched-pip.sh blocked_roots.py /opt/dw-ci/
# apt checks package signatures rather than TLS trust. It refreshes the OS CA
# store, which must then exclude the withdrawn roots before any TLS download.
# CVE-2026-109518 (durable-workflow/.github#295): the unpinned parent's APT may
# follow a redirect on a retried download, so retries are off first.
RUN printf 'Acquire::Retries "0";\n' > /etc/apt/apt.conf.d/99-no-retries \
    && apt-get update && apt-get install -y --no-install-recommends ca-certificates php-cli php-curl unzip \
    && rm -r /var/lib/apt/lists/* \
    && python3 /opt/dw-ci/blocked_roots.py /etc/ssl/certs/ca-certificates.crt
COPY --from=composer /usr/bin/composer /usr/bin/composer
# Composer trusts only the pinned image's checked store and an empty directory.
COPY --from=composer /etc/ssl/certs/ca-certificates.crt /etc/composer-trust/ca.pem
RUN install -d -m 0555 /etc/composer-trust/no-ca-directory \
    && python3 /opt/dw-ci/blocked_roots.py /etc/composer-trust/ca.pem
ENV COMPOSER_CAFILE=/etc/composer-trust/ca.pem COMPOSER_CAPATH=/etc/composer-trust/no-ca-directory
# The Python SDK lives in a venv whose pip is the hash-pinned release and
# trusts only its verified bundle; python3 resolves to that venv.
ENV PATH=/opt/python/venv/bin:$PATH
RUN mkdir -p /opt/php /opt/python && cd /opt/php \
    && composer require --update-no-dev --no-scripts --no-plugins --no-interaction --no-progress "durable-workflow/sdk:${PHP_SDK_VERSION}" \
    && /usr/local/bin/python3 -m venv /opt/python/venv \
    && sh /opt/dw-ci/bootstrap-patched-pip.sh /opt/python/venv/bin/python \
    && pip install --no-cache-dir --report /opt/python/install-report.json --find-links "https://raw.githubusercontent.com/durable-workflow/.github/d6e7379bb260b7ae535f90b26987e773124503f7/conformance/ci-only/durable_workflow-2.65.0-py3-none-any.whl" "durable-workflow==${PYTHON_SDK_VERSION}"
# The official CLI: the release's standalone binary for this platform,
# checked against the release's SHA256SUMS before it is installed.
COPY native-sdk-cli-install.py /opt/dw-ci/
RUN python3 /opt/dw-ci/native-sdk-cli-install.py "${CLI_VERSION}" /opt/dw-cli && ln -s /opt/dw-cli/dw /usr/local/bin/dw
COPY native-sdk-* /fixtures/
USER 1000:1000
WORKDIR /fixtures
