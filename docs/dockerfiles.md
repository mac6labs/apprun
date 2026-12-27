# Starter Dockerfiles

AppRun builds the Dockerfile in your repository. Save one of these as `Dockerfile`, then set the service's **Container port** to the port it listens on.

Whatever you use, the app must:

- listen on `0.0.0.0`, not `127.0.0.1`
- answer the service's **Health path** with a 2xx status, not a redirect
- keep its data in an external database or storage service, because files in the container are lost on every deploy

Add a `.gitignore` for files such as `.env` and `node_modules`. AppRun builds from a fresh clone, so anything not in Git isn't in the build.

## Node

Port `3000`. Needs a `package-lock.json` and a `start` script.

```dockerfile
# syntax=docker/dockerfile:1
FROM node:22-alpine
WORKDIR /app
ENV NODE_ENV=production
COPY package.json package-lock.json ./
RUN --mount=type=cache,target=/root/.npm npm ci --omit=dev
COPY . .
USER node
EXPOSE 3000
CMD ["npm", "start"]
```

If the app has a build step, such as TypeScript or Next.js, install everything, then build:

```dockerfile
# syntax=docker/dockerfile:1
FROM node:22-alpine
WORKDIR /app
COPY package.json package-lock.json ./
RUN --mount=type=cache,target=/root/.npm npm ci
COPY . .
RUN npm run build && npm prune --omit=dev
ENV NODE_ENV=production
USER node
EXPOSE 3000
CMD ["npm", "start"]
```

## Python

Port `8000`. Needs a `requirements.txt` that includes `gunicorn`. Replace `app:app` with your module and application, such as `mysite.wsgi` for Django.

```dockerfile
# syntax=docker/dockerfile:1
FROM python:3.13-slim
WORKDIR /app
ENV PYTHONUNBUFFERED=1
COPY requirements.txt .
RUN --mount=type=cache,target=/root/.cache/pip pip install -r requirements.txt
COPY . .
RUN useradd --system app
USER app
EXPOSE 8000
CMD ["gunicorn", "--bind", "0.0.0.0:8000", "app:app"]
```

`PYTHONUNBUFFERED=1` makes `print` output appear in the logs right away.

## Go

Port `8080`. Builds the `main` package in the repository root.

```dockerfile
# syntax=docker/dockerfile:1
FROM golang:1.25-alpine AS build
WORKDIR /src
COPY go.* ./
RUN --mount=type=cache,target=/go/pkg/mod go mod download
COPY . .
RUN --mount=type=cache,target=/go/pkg/mod --mount=type=cache,target=/root/.cache/go-build \
    CGO_ENABLED=0 go build -o /app .

FROM alpine:3.22
RUN apk add --no-cache ca-certificates tzdata
COPY --from=build /app /app
USER nobody
EXPOSE 8080
CMD ["/app"]
```

## Static site

Port `80`. Serves the files in `public/` with Caddy.

```dockerfile
FROM caddy:2-alpine
COPY public/ /srv
CMD ["caddy", "file-server", "--root", "/srv", "--listen", ":80"]
```

For a site made by a generator or bundler, build it first. This example uses npm and a `dist/` folder:

```dockerfile
# syntax=docker/dockerfile:1
FROM node:22-alpine AS build
WORKDIR /src
COPY package.json package-lock.json ./
RUN --mount=type=cache,target=/root/.npm npm ci
COPY . .
RUN npm run build

FROM caddy:2-alpine
COPY --from=build /src/dist /srv
CMD ["caddy", "file-server", "--root", "/srv", "--listen", ":80"]
```

A single-page app needs unknown addresses to return `index.html`. Add this `Caddyfile` to the repository:

```
:80 {
	root * /srv
	encode gzip
	try_files {path} /index.html
	file_server
}
```

Then replace the last line of the Dockerfile with:

```dockerfile
COPY Caddyfile /etc/caddy/Caddyfile
```

## Private packages

Every variable of the service is available during the build as a secret with the same name. It never becomes part of the image. For a private npm registry, add the variable `NPM_TOKEN`, then:

```dockerfile
RUN --mount=type=secret,id=NPM_TOKEN,env=NPM_TOKEN npm ci
```

This needs the `# syntax=docker/dockerfile:1` line at the top.
