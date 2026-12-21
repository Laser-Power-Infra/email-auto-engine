# The form filler's image (fill.js): slim Node with only Chromium (and its system libraries) and a virtual screen.
FROM node:24-bookworm-slim

ENV PLAYWRIGHT_BROWSERS_PATH=/ms-playwright
WORKDIR /form
COPY package.json package-lock.json ./
# Only the full Chromium (--no-shell: the headless shell is not used), with what it needs from Debian, and Xvfb.
RUN npm ci --omit=dev \
    && npx playwright install --with-deps --no-shell chromium \
    && apt-get install -y --no-install-recommends xvfb \
    && rm -rf /var/lib/apt/lists/* /root/.npm
COPY fill.js ./

USER node
EXPOSE 3000
# A virtual screen for the browser: Smartsheet leaves its form blank for a headless one. Its start-up chatter goes
# nowhere. (xvfb-run hangs as the container's first process, so Xvfb is started directly.)
ENV DISPLAY=:99
CMD ["sh", "-c", "Xvfb :99 -screen 0 1280x1024x24 -nolisten tcp >/dev/null 2>&1 & exec node fill.js"]
