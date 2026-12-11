# The official Playwright 1.66.0 image (Ubuntu 24.04 with the browsers this
# @playwright/test version expects), pinned as its multi-architecture index.
FROM mcr.microsoft.com/playwright:v1.66.0-noble@sha256:34fd38488e4367bb217f88795119f8f07eb2822ee8684d7f24d3430945319bbe
WORKDIR /e2e
COPY package.json package-lock.json /e2e/
RUN npm ci --ignore-scripts --no-audit --no-fund
COPY playwright.config.ts /e2e/
COPY tests /e2e/tests
ENV HOME=/tmp
ENTRYPOINT ["npx", "--no-install", "playwright", "test"]
