# lode in CI

The idea: the CI runner keeps one lode store for every pipeline of every
project. Each package is downloaded and unpacked once; servers only pull
finished images and never run `npm ci` themselves.

## GitLab (self-hosted runner, Docker executor)

1. Give every job the same volume at `/lode`. In the runner's
   `config.toml`:

   ```toml
   [[runners]]
     executor = "docker"
     [runners.docker]
       volumes = ["/cache", "lode-store:/lode"]
   ```

   The runner picks the change up by itself. Jobs that run in parallel can
   share the store safely: files are written atomically and named by their
   hash.

2. Build the image in a job based on `ghcr.io/nema-im/lode-kaniko`:

   ```yaml
   build_image:
     image:
       name: ghcr.io/nema-im/lode-kaniko:0.2
       entrypoint: [""]
     variables:
       LODE_HOME: /lode
     script:
       # node_modules for the image's platform (the job runs on Linux musl;
       # pass --platform linux-x64-gnu for a Debian-based image)
       - lode install "$CI_PROJECT_DIR" --omit-dev --platform host
       # let node_modules into the build context for this build
       - sed -i '/^node_modules$/d' .dockerignore
       - mkdir -p /kaniko/.docker
       - echo "{\"auths\":{\"$CI_REGISTRY\":{\"auth\":\"$(printf '%s:%s' "$CI_REGISTRY_USER" "$CI_REGISTRY_PASSWORD" | base64 | tr -d '\n')\"}}}" > /kaniko/.docker/config.json
       - /kaniko/executor --context "$CI_PROJECT_DIR" --destination "$CI_REGISTRY_IMAGE:$CI_COMMIT_SHORT_SHA"
   ```

   The Dockerfile then just copies the context (`COPY . .`) instead of
   running `npm ci`. To keep one Dockerfile for both ways, select the
   dependency stage with a build argument:

   ```dockerfile
   ARG DEPS=npm
   FROM node:22-alpine AS deps-npm
   WORKDIR /app
   COPY package.json package-lock.json ./
   RUN npm ci --omit=dev
   FROM node:22-alpine AS deps-lode
   RUN mkdir -p /app/node_modules   # comes with COPY . . below
   FROM deps-${DEPS} AS dependencies

   FROM node:22-alpine
   WORKDIR /app
   COPY --from=dependencies /app/node_modules ./node_modules
   COPY . .
   CMD ["node", "server.js"]
   ```

   and build with `--build-arg DEPS=lode --skip-unused-stages`.

3. Tools: the job image needs no node, bun, uv or php. lode fetches what
   the project pins into `/lode/tools` once, and every later job on the
   runner reuses it. `LODE_TOOLS=lode` makes jobs ignore tools baked into
   the image (reproducible across images); `lode tools install node@22`
   warms the store ahead of time.

4. Private registries: `${VAR}` in `.npmrc` is taken from the job
   environment (for GitLab's package registry, `GITLAB_TOKEN: $CI_JOB_TOKEN`
   or a deploy token).

5. Keep the store in bounds now and then (a scheduled pipeline):
   `LODE_HOME=/lode LODE_MAX_STORE_GB=50 lode gc`.

## GitHub Actions (hosted runners)

Hosted runners start empty, so the store goes into the Actions cache:

```yaml
- uses: actions/cache@v4
  with:
    path: ~/.lode
    key: lode-${{ runner.os }}-${{ hashFiles('**/package-lock.json') }}
    restore-keys: lode-${{ runner.os }}-
- run: lode install --omit-dev
```

On self-hosted runners use a fixed `LODE_HOME` on the machine instead.

## Docker builds without CI changes

Copy the binary into a build stage and give it a BuildKit cache mount; all
builds on that machine share the store:

```dockerfile
COPY --from=ghcr.io/nema-im/lode:0.2 /usr/local/bin/lode /usr/local/bin/lode
RUN --mount=type=cache,id=lode,target=/root/.lode lode install --omit-dev
```
