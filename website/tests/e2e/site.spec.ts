import { expect, test, type Page } from "@playwright/test";

const base = "/";

/** What the crawl found on one page or asset. */
interface Visit {
  path: string;
  status: number | undefined;
  /** Pixels the page scrolls horizontally; undefined for non-HTML responses. */
  overflow?: number;
}

// Visits every page reachable from the home page on a 375px wide screen, and
// requests every asset those pages reference. Crawls once for all tests.
async function crawl(page: Page): Promise<Visit[]> {
  await page.setViewportSize({ width: 375, height: 812 });
  const visits = new Map<string, Visit>();
  const queue = [base];
  while (queue.length > 0) {
    const path = queue.shift() as string;
    if (visits.has(path)) continue;
    const response = await page.goto(path);
    const visit: Visit = { path, status: response?.status() };
    visits.set(path, visit);
    if (!response?.headers()["content-type"]?.includes("text/html")) continue;
    visit.overflow = await page.evaluate(
      () => document.documentElement.scrollWidth - window.innerWidth,
    );
    queue.push(...(await internalUrls(page, "a[href]", "href")));
    for (const asset of await assetUrls(page)) {
      if (visits.has(asset)) continue;
      const assetResponse = await page.request.get(asset);
      visits.set(asset, { path: asset, status: assetResponse.status() });
    }
  }
  return [...visits.values()];
}

// Returns the paths of the stylesheets, icons, scripts and images on the page.
async function assetUrls(page: Page): Promise<string[]> {
  return [
    ...(await internalUrls(page, "link[href]", "href")),
    ...(await internalUrls(page, "[src]", "src")),
  ];
}

// Returns the paths in `attribute` of the elements matching `selector` that
// stay on the site.
async function internalUrls(
  page: Page,
  selector: string,
  attribute: "href" | "src",
): Promise<string[]> {
  const urls = await page
    .locator(selector)
    .evaluateAll(
      (elements, name) =>
        elements.map(
          (element) =>
            new URL(element.getAttribute(name) ?? "", document.baseURI).href,
        ),
      attribute,
    );
  const origin = new URL(page.url()).origin;
  return urls
    .map((url) => new URL(url))
    .filter((url) => url.origin === origin)
    .map((url) => url.pathname);
}

// Returns the content of the Open Graph `property` on the page.
async function meta(page: Page, property: string): Promise<string | null> {
  return page.locator(`meta[property="${property}"]`).getAttribute("content");
}

let visits: Visit[] = [];

test.beforeAll(async ({ browser }) => {
  const page = await browser.newPage();
  visits = await crawl(page);
  await page.close();
});

test("every internal link and asset resolves under the base path", () => {
  const broken = visits.filter((visit) => visit.status !== 200);

  expect(broken).toEqual([]);
  expect(visits.map((visit) => visit.path)).toEqual(
    expect.arrayContaining([
      `${base}docs/`,
      `${base}docs/quickstart/`,
      `${base}favicon.svg`,
    ]),
  );
});

test("the docs sidebar lists the pages in reading order", async ({ page }) => {
  await page.goto(`${base}docs/`);

  const titles = await page
    .locator("#starlight__sidebar ul.top-level a")
    .evaluateAll((links) => links.map((link) => link.textContent?.trim()));

  expect(titles).toEqual([
    "Introduction",
    "Installation",
    "Quickstart",
    "Installing an agent",
    "Configuration",
    "Networking",
    "Secrets",
    "MCP servers",
    "Editor support",
    "Custom images",
    "Usage scenarios",
    "Sandbox lifecycle",
    "Command-line reference",
    "Troubleshooting",
    "Reporting security issues",
  ]);
});

test("no page scrolls horizontally on a 375px wide screen", () => {
  const overflowing = visits.filter((visit) => (visit.overflow ?? 0) > 0);

  expect(overflowing).toEqual([]);
});

test("no code block or terminal scrolls horizontally at desktop width", async ({
  page,
}) => {
  await page.setViewportSize({ width: 1280, height: 800 });
  const pages = visits.filter((visit) => visit.overflow !== undefined);
  const scrolling: string[] = [];
  for (const { path } of pages) {
    await page.goto(path);
    const count = await page
      .locator("pre")
      .evaluateAll(
        (blocks) =>
          blocks.filter((block) => block.scrollWidth > block.clientWidth)
            .length,
      );
    if (count > 0) scrolling.push(path);
  }

  expect(pages.length).toBeGreaterThan(1);
  expect(scrolling).toEqual([]);
});

test("the docs default to the light theme", async ({ page }) => {
  await page.emulateMedia({ colorScheme: "dark" });

  await page.goto(`${base}docs/`);

  await expect(page.locator("html")).toHaveAttribute("data-theme", "light");
});

test("the docs keep a theme the reader chose", async ({ page }) => {
  await page.addInitScript(() =>
    localStorage.setItem("starlight-theme", "dark"),
  );

  await page.goto(`${base}docs/`);

  await expect(page.locator("html")).toHaveAttribute("data-theme", "dark");
});

test("the docs link back to the landing page on a phone", async ({ page }) => {
  await page.setViewportSize({ width: 375, height: 812 });

  await page.goto(`${base}docs/quickstart/`);

  await expect(page.locator(`header a[href="${base}"]`).first()).toBeVisible();
});

test("the landing page and the docs share the social card", async ({
  page,
}) => {
  for (const path of [base, `${base}docs/quickstart/`]) {
    await page.goto(path);

    const image = await page
      .locator('meta[property="og:image"]')
      .getAttribute("content");
    expect(image).toBe(`https://firebrick-sandbox.dev${base}social-card.png`);
    await expect(page.locator('meta[name="twitter:card"]')).toHaveAttribute(
      "content",
      "summary_large_image",
    );
    await expect(page.locator('meta[property="og:image:alt"]')).toHaveAttribute(
      "content",
      /\S/,
    );
    const response = await page.request.get(new URL(image ?? "").pathname);
    expect(response.headers()["content-type"]).toBe("image/png");
    // A PNG stores its width and height in the IHDR chunk, at bytes 16 to 23.
    const png = await response.body();
    expect(await meta(page, "og:image:width")).toBe(
      String(png.readUInt32BE(16)),
    );
    expect(await meta(page, "og:image:height")).toBe(
      String(png.readUInt32BE(20)),
    );
  }
});
