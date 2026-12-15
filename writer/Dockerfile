# The chain-writer sidecar: the TypeScript source on the pinned Node
# image, run as it is. Node strips the types itself, the same way the
# package scripts and CI run the code, so there is no build step and no
# dev dependency in the image. The base image is held still by digest.
FROM node:22.24.0-trixie-slim@sha256:8aab0e10f343ab58893adc2250a47ec2bd1d3bf0d255e2d971a3045abbaea4e1
WORKDIR /app
COPY package.json package-lock.json ./
RUN npm ci --omit=dev && npm cache clean --force
COPY src ./src
USER node
# The endpoint, the key file and the listener come from the environment
# (see compose.yaml).
CMD ["node", "src/service.ts"]
