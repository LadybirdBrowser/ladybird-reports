import { createServer } from "node:http";

const port = 3101;
const issueStates = new Map();
let latestCreatedIssue;
let latestComment;
let latestUpload;
const issueFieldValues = new Map();
let issueFieldVisibility = "organization_members_only";
let issueResponseDelayMs = 0;
let membershipDenied = false;
let refreshCount = 0;
let issuedTokenCount = 0;
const activeRefreshTokens = new Set();

function sendJson(response, status, value) {
  response.writeHead(status, { "content-type": "application/json" });
  response.end(JSON.stringify(value));
}

const server = createServer((request, response) => {
  const url = new URL(request.url, `http://127.0.0.1:${port}`);
  console.log(`${request.method} ${url.pathname}`);

  if (request.method === "GET" && url.pathname === "/login/oauth/authorize") {
    const callback = new URL(url.searchParams.get("redirect_uri"));
    if (callback.origin !== "http://127.0.0.1:3100" || callback.pathname !== "/auth/callback") {
      sendJson(response, 400, { message: "Invalid callback" });
      return;
    }

    callback.searchParams.set("code", "browser-test-oauth-code");
    callback.searchParams.set("state", url.searchParams.get("state"));
    response.writeHead(302, { location: callback.toString() });
    response.end();
    return;
  }

  if (request.method === "POST" && url.pathname === "/login/oauth/access_token") {
    let body = "";
    request.setEncoding("utf8");
    request.on("data", (chunk) => { body += chunk; });
    request.on("end", () => {
      const parameters = new URLSearchParams(body);
      if (parameters.get("grant_type") === "refresh_token") {
        const refreshToken = parameters.get("refresh_token");
        if (!activeRefreshTokens.delete(refreshToken)) {
          sendJson(response, 400, { error: "bad_refresh_token" });
          return;
        }

        refreshCount += 1;
        const rotatedRefreshToken = `browser-test-refresh-rotated-${refreshCount}`;
        activeRefreshTokens.add(rotatedRefreshToken);
        sendJson(response, 200, {
          access_token: `browser-test-token-${refreshCount}`,
          expires_in: 600,
          refresh_token: rotatedRefreshToken,
          refresh_token_expires_in: 3600,
        });
        return;
      }

      issuedTokenCount += 1;
      const issuedRefreshToken = `browser-test-refresh-${issuedTokenCount}`;
      activeRefreshTokens.add(issuedRefreshToken);
      sendJson(response, 200, {
        access_token: "browser-test-token",
        expires_in: 600,
        refresh_token: issuedRefreshToken,
        refresh_token_expires_in: 3600,
      });
    });
    return;
  }

  if (request.method === "GET" && url.pathname === "/test/token-refresh-count") {
    sendJson(response, 200, { count: refreshCount });
    return;
  }

  if (request.method === "GET" && url.pathname === "/user") {
    sendJson(response, 200, { id: 12345, login: "browser-tester" });
    return;
  }

  if (
    request.method === "GET" &&
    url.pathname === "/orgs/LadybirdBrowser/teams/maintainers/memberships/browser-tester"
  ) {
    if (membershipDenied) {
      sendJson(response, 404, { message: "Not Found" });
      return;
    }

    sendJson(response, 200, { state: "active" });
    return;
  }

  if (request.method === "POST" && url.pathname === "/test/membership-denied") {
    membershipDenied = url.searchParams.get("denied") === "true";
    sendJson(response, 200, { denied: membershipDenied });
    return;
  }

  if (request.method === "GET" && url.pathname === "/test/latest-created-issue") {
    sendJson(response, 200, latestCreatedIssue ?? {});
    return;
  }

  if (request.method === "GET" && url.pathname === "/test/latest-comment") {
    sendJson(response, 200, latestComment ?? {});
    return;
  }

  if (request.method === "POST" && url.pathname === "/test/issue-response-delay") {
    const milliseconds = Number(url.searchParams.get("milliseconds"));
    issueResponseDelayMs = Number.isFinite(milliseconds) && milliseconds >= 0
      ? milliseconds
      : 0;
    sendJson(response, 200, { milliseconds: issueResponseDelayMs });
    return;
  }

  if (request.method === "POST" && url.pathname === "/test/field-visibility") {
    let body = "";
    request.setEncoding("utf8");
    request.on("data", (chunk) => {
      body += chunk;
    });
    request.on("end", () => {
      issueFieldVisibility = JSON.parse(body).visibility;
      sendJson(response, 200, { visibility: issueFieldVisibility });
    });
    return;
  }

  const testIssueField = url.pathname.match(/^\/test\/issue-field\/(\d+)$/);
  if (request.method === "GET" && testIssueField) {
    sendJson(response, 200, {
      value: issueFieldValues.get(Number(testIssueField[1])) ?? null,
    });
    return;
  }

  if (request.method === "GET" && url.pathname === "/orgs/LadybirdBrowser/issue-fields") {
    sendJson(response, 200, [{
      id: 98500,
      name: "Ladybird Reports",
      data_type: "text",
      visibility: issueFieldVisibility,
    }]);
    return;
  }

  const issueFieldMatch = url.pathname.match(
    /^\/repos\/[^/]+\/[^/]+\/issues\/(\d+)\/issue-field-values$/,
  );
  if (request.method === "POST" && issueFieldMatch) {
    let body = "";
    request.setEncoding("utf8");
    request.on("data", (chunk) => {
      body += chunk;
    });
    request.on("end", () => {
      const field = JSON.parse(body).issue_field_values[0];
      if (field.field_id !== 98500) {
        sendJson(response, 422, { message: "Invalid field" });
        return;
      }
      issueFieldValues.set(Number(issueFieldMatch[1]), field.value);
      sendJson(response, 200, [{
        issue_field_id: field.field_id,
        data_type: "text",
        value: field.value,
      }]);
    });
    return;
  }

  // A merged pull request and a commit on the default branch resolve reports; the rest are there to be refused.
  const pullRequests = new Map([
    [8100, { title: "LibWeb: Fix the bulk fixture crash", merged: true }],
    [8101, { title: "LibWeb: Draft that never merged", merged: false }],
  ]);
  const commits = new Map([
    ["0123456789abcdef0123456789abcdef01234567", { message: "LibWeb: Stop the fixture crash\n\nDetails.", onDefaultBranch: true }],
    ["fedcba9876543210fedcba9876543210fedcba98", { message: "LibWeb: A commit on a side branch", onDefaultBranch: false }],
  ]);
  const commitJson = ([sha, commit]) => ({
    sha,
    html_url: `https://github.com/LadybirdBrowser/ladybird/commit/${sha}`,
    commit: { message: commit.message },
  });

  if (request.method === "GET" && url.pathname === "/search/issues" && /\bis:pr\b/.test(url.searchParams.get("q") ?? "")) {
    sendJson(response, 200, {
      items: [...pullRequests].filter(([, pull]) => pull.merged).map(([number, pull]) => ({
        id: number + 90000,
        number,
        title: pull.title,
        body: "",
        html_url: `https://github.com/LadybirdBrowser/ladybird/pull/${number}`,
        state: "closed",
        updated_at: "2026-09-15T12:00:00Z",
      })),
    });
    return;
  }

  const pullMatch = url.pathname.match(/^\/repos\/[^/]+\/[^/]+\/pulls\/(\d+)$/);
  if (request.method === "GET" && pullMatch) {
    const number = Number(pullMatch[1]);
    const pull = pullRequests.get(number);
    if (!pull) {
      sendJson(response, 404, { message: "Not Found" });
      return;
    }
    sendJson(response, 200, {
      number,
      title: pull.title,
      html_url: `https://github.com/LadybirdBrowser/ladybird/pull/${number}`,
      merged_at: pull.merged ? "2026-09-20T12:00:00Z" : null,
    });
    return;
  }

  if (request.method === "GET" && url.pathname === "/search/commits") {
    const words = (url.searchParams.get("q") ?? "").replace(/repo:\S+/, "").trim().toLowerCase();
    sendJson(response, 200, {
      items: [...commits].filter(([, commit]) => commit.message.toLowerCase().includes(words)).map(commitJson),
    });
    return;
  }

  const commitMatch = url.pathname.match(/^\/repos\/[^/]+\/[^/]+\/commits\/([0-9a-f]{7,40})$/);
  if (request.method === "GET" && commitMatch) {
    const found = [...commits].find(([sha]) => sha.startsWith(commitMatch[1]));
    if (!found) {
      sendJson(response, 404, { message: "No commit found for SHA" });
      return;
    }
    sendJson(response, 200, commitJson(found));
    return;
  }

  const compareMatch = url.pathname.match(/^\/repos\/[^/]+\/[^/]+\/compare\/master\.\.\.([0-9a-f]{40})$/);
  if (request.method === "GET" && compareMatch) {
    const commit = commits.get(compareMatch[1]);
    sendJson(response, 200, { status: commit?.onDefaultBranch ? "behind" : "diverged" });
    return;
  }

  if (request.method === "GET" && url.pathname === "/search/issues") {
    sendJson(response, 200, {
      items: [
        {
          id: 94812,
          number: 4812,
          title: "Intermittent navigation timeout",
          body: "Reports collected while investigating navigation stalls.",
          html_url: "https://github.com/LadybirdBrowser/ladybird/issues/4812",
          state: issueStates.get(4812) ?? "open",
          updated_at: "2026-09-15T12:00:00Z",
        },
        {
          id: 96200,
          number: 6200,
          title: "Investigate renderer overlap",
          body: "Renderer overlap reproduced in the current build.",
          html_url: "https://github.com/LadybirdBrowser/ladybird/issues/6200",
          state: issueStates.get(6200) ?? "open",
          updated_at: "2026-09-15T12:00:00Z",
        },
      ],
    });
    return;
  }

  if (request.method === "GET" && /^\/repos\/[^/]+\/[^/]+$/.test(url.pathname)) {
    sendJson(response, 200, { id: 4242, default_branch: "master" });
    return;
  }

  if (request.method === "POST" && url.pathname === "/user-attachments/assets") {
    const chunks = [];
    request.on("data", (chunk) => chunks.push(chunk));
    request.on("end", () => {
      latestUpload = {
        name: url.searchParams.get("name"),
        content_type: url.searchParams.get("content_type"),
        repository_id: url.searchParams.get("repository_id"),
        authorized: request.headers.authorization === "Bearer browser-test-upload-token",
        size: Buffer.concat(chunks).length,
      };
      sendJson(response, 201, {
        url: "https://github.com/user-attachments/assets/00000000-0000-4000-8000-000000000001",
      });
    });
    return;
  }

  // GitHub redirects an uploaded image to signed storage, which is another address.
  const assetMatch = url.pathname.match(/^\/user-attachments\/assets\/([0-9a-f-]{36})$/);
  if (request.method === "GET" && assetMatch) {
    response.writeHead(302, { location: `/test/asset-storage/${assetMatch[1]}` });
    response.end();
    return;
  }

  if (request.method === "GET" && url.pathname.startsWith("/test/asset-storage/")) {
    response.writeHead(200, { "content-type": "image/png" });
    response.end(Buffer.from(
      "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==",
      "base64",
    ));
    return;
  }

  if (request.method === "GET" && url.pathname === "/test/latest-upload") {
    sendJson(response, 200, latestUpload ?? null);
    return;
  }

  const issueMatch = url.pathname.match(/^\/repos\/[^/]+\/[^/]+\/issues\/(\d+)$/);
  if (request.method === "GET" && issueMatch) {
    const number = Number(issueMatch[1]);
    const issue = {
      id: number + 90000,
      number,
      title: number === 6200
        ? "Investigate renderer overlap"
        : number === 4812
          ? "Intermittent navigation timeout"
          : latestCreatedIssue?.title ?? "GitHub issue",
      body: number === 6200
        ? "Renderer overlap reproduced in the current build."
        : number === 4812
          ? "Reports collected while investigating navigation stalls."
          : latestCreatedIssue?.body ?? "",
      html_url: `https://github.com/LadybirdBrowser/ladybird/issues/${number}`,
      state: issueStates.get(number) ?? "open",
      updated_at: new Date().toISOString(),
    };
    setTimeout(() => sendJson(response, 200, issue), issueResponseDelayMs);
    return;
  }

  // Reopening the resolved fixture issue, as a regression does.
  if (request.method === "PATCH" && issueMatch) {
    const number = Number(issueMatch[1]);
    let body = "";
    request.setEncoding("utf8");
    request.on("data", (chunk) => {
      body += chunk;
    });
    request.on("end", () => {
      const state = JSON.parse(body).state;
      issueStates.set(number, state);
      sendJson(response, 200, {
        id: number + 90000,
        number,
        title: number === 5000 ? "Fixed in a nightly" : "GitHub issue",
        body: number === 5000 ? "Already fixed." : "",
        html_url: `https://github.com/LadybirdBrowser/ladybird/issues/${number}`,
        state,
        updated_at: new Date().toISOString(),
      });
    });
    return;
  }

  const commentMatch = url.pathname.match(/^\/repos\/[^/]+\/[^/]+\/issues\/(\d+)\/comments$/);
  if (request.method === "POST" && commentMatch) {
    let body = "";
    request.setEncoding("utf8");
    request.on("data", (chunk) => {
      body += chunk;
    });
    request.on("end", () => {
      latestComment = { number: Number(commentMatch[1]), body: JSON.parse(body).body };
      sendJson(response, 201, { id: 70000 });
    });
    return;
  }

  if (request.method === "POST" && /\/issues$/.test(url.pathname)) {
    let body = "";
    request.setEncoding("utf8");
    request.on("data", (chunk) => {
      body += chunk;
    });
    request.on("end", () => {
      const issue = JSON.parse(body);
      latestCreatedIssue = issue;
      issueStates.set(7300, "open");
      sendJson(response, 201, {
        id: 97300,
        number: 7300,
        title: issue.title,
        body: issue.body,
        html_url: "https://github.com/LadybirdBrowser/ladybird/issues/7300",
        state: "open",
        updated_at: "2026-09-15T12:00:00Z",
      });
    });
    return;
  }

  sendJson(response, 404, { message: "Not found" });
});

server.listen(port, "127.0.0.1");
