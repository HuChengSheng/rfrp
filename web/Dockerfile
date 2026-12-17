FROM node:22-alpine AS deps
WORKDIR /web
COPY package.json package-lock.json ./
RUN npm ci --ignore-scripts --no-audit --no-fund --fetch-retries=2 --fetch-timeout=30000

FROM deps AS build
COPY . .
RUN --network=none npm run build
RUN --network=none cp node_modules/vue/LICENSE dist/vue-license.txt

FROM scratch
COPY --from=build /web/dist/ /
