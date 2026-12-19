interface BannerData {
  id: string;
  enabled: boolean;
  message: string;
  link?: string;
  linkText?: string;
  expires?: string;
}

const dismissedKey = "jdx-banner-dismissed";
const cacheKey = "jdx-banner-cache";

function isCurrent(banner: BannerData): boolean {
  if (!banner.enabled) return false;
  if (!banner.expires) return true;
  const expiration = Date.parse(banner.expires);
  return Number.isNaN(expiration) || Date.now() < expiration;
}

function isHttpUrl(value: string): boolean {
  try {
    const url = new URL(value);
    return url.protocol === "https:" || url.protocol === "http:";
  } catch {
    return false;
  }
}

function clearOffset(clearCache: boolean): void {
  document.documentElement.style.removeProperty("--vp-layout-top-height");
  if (clearCache) {
    try {
      localStorage.removeItem(cacheKey);
    } catch {
      // Ignore storage access errors.
    }
  }
}

export function initBanner(): void {
  if (typeof window === "undefined") return;

  window.addEventListener("DOMContentLoaded", async () => {
    const controller = new AbortController();
    const timeout = window.setTimeout(() => controller.abort(), 5000);
    try {
      const response = await fetch("https://jdx.dev/banner.json", {
        signal: controller.signal,
      });
      if (!response.ok) {
        clearOffset(true);
        return;
      }
      const banner = (await response.json()) as BannerData;
      if (!banner?.id || !isCurrent(banner)) {
        clearOffset(true);
        return;
      }
      if (localStorage.getItem(dismissedKey) === banner.id) {
        clearOffset(true);
        return;
      }

      const element = document.createElement("div");
      element.className = "jdx-banner";
      element.setAttribute("role", "region");
      element.setAttribute("aria-label", "Site announcement");

      const message = document.createElement("span");
      message.textContent = banner.message;
      element.appendChild(message);

      if (banner.link && isHttpUrl(banner.link)) {
        const link = document.createElement("a");
        link.href = banner.link;
        link.rel = "noopener";
        link.target = "_blank";
        link.textContent = banner.linkText || "Learn more";
        element.appendChild(link);
      }

      const dismiss = document.createElement("button");
      dismiss.type = "button";
      dismiss.setAttribute("aria-label", "Dismiss announcement");
      dismiss.textContent = "×";
      dismiss.addEventListener("click", () => {
        try {
          localStorage.setItem(dismissedKey, banner.id);
        } catch {
          // Ignore storage quota issues.
        }
        element.remove();
        clearOffset(true);
      });
      element.appendChild(dismiss);
      document.body.prepend(element);

      const syncHeight = () => {
        const height = `${element.offsetHeight}px`;
        document.documentElement.style.setProperty(
          "--vp-layout-top-height",
          height,
        );
        try {
          localStorage.setItem(
            cacheKey,
            JSON.stringify({
              id: banner.id,
              height,
              width: window.innerWidth,
              fontSize: getComputedStyle(document.documentElement).fontSize,
              pixelRatio: window.devicePixelRatio,
              cachedAt: Date.now(),
              expires: banner.expires,
            }),
          );
        } catch {
          // Ignore storage quota issues.
        }
      };
      new ResizeObserver(syncHeight).observe(element);
      syncHeight();
    } catch {
      // Announcements should never prevent documentation from loading, and a
      // failed fetch should not leave a stale reserved offset above the nav.
      clearOffset(true);
    } finally {
      window.clearTimeout(timeout);
    }
  });
}
