# The chain-writer sidecar: the TypeScript source on the pinned Node
# image, run as it is. Node strips the types itself, the same way the
# package scripts and CI run the code, so there is no build step and no
# dev dependency in the image. The base image is held still by digest.
FROM node:22.23.5-trixie-slim@sha256:f0960f8dc047f358e3fb428f36ccba21732194fa5f0cac849f401e63e62fb9e6
WORKDIR /app
COPY package.json package-lock.json ./
RUN npm ci --omit=dev && npm cache clean --force
COPY src ./src
USER node
# The endpoint, the key file and the listener come from the environment
# (see compose.yaml).
CMD ["node", "src/service.ts"]
