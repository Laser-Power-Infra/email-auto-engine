# The form filler's image (fill.js). Microsoft's Playwright image carries Chromium and its system libraries; its
# version must stay the same as playwright in package.json.
FROM mcr.microsoft.com/playwright:v1.66.1-noble

WORKDIR /form
COPY package.json package-lock.json ./
RUN npm ci --omit=dev
COPY fill.js ./

USER pwuser
EXPOSE 3000
# A virtual screen for the browser: Smartsheet leaves its form blank for a headless one.
# (xvfb-run hangs as the container's first process, so Xvfb is started directly.)
ENV DISPLAY=:99
CMD ["sh", "-c", "Xvfb :99 -screen 0 1280x1024x24 -nolisten tcp & exec node fill.js"]
