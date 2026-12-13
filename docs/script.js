/**
 * PixelSlim Landing Page
 * Lightweight interactions for downloading and navigation.
 * Note: PixelSlim is a native macOS desktop application, not an in-browser converter.
 */

(function () {
  'use strict';

  // Clicking the product showcase window directs users to download the native macOS app
  const showcaseWindow = document.getElementById('product-showcase-window');
  const downloadBtn = document.getElementById('btn-primary-download');

  if (showcaseWindow && downloadBtn) {
    showcaseWindow.addEventListener('click', () => {
      downloadBtn.scrollIntoView({ behavior: 'smooth', block: 'center' });
      downloadBtn.focus();
    });
  }

  // Keep download link and version badge synced with the latest GitHub Release
  const versionBadge = document.getElementById('hero-version-badge');
  const showcaseBadge = document.querySelector('.showcase-footer-badge');
  if (downloadBtn) {
    fetch('https://api.github.com/repos/zeospec/PixelSlim/releases/latest', {
      headers: { Accept: 'application/vnd.github.v3+json' }
    })
      .then((res) => (res.ok ? res.json() : null))
      .then((release) => {
        if (!release) return;
        const dmgAsset = Array.isArray(release.assets)
          && release.assets.find((a) => a.name && a.name.endsWith('.dmg'));
        if (dmgAsset && dmgAsset.browser_download_url) {
          downloadBtn.href = dmgAsset.browser_download_url;
        }
        if (release.tag_name) {
          if (versionBadge) {
            versionBadge.textContent = release.tag_name;
            versionBadge.setAttribute('aria-label', `Version ${release.tag_name.replace(/^v/, '')}`);
          }
          if (showcaseBadge) {
            showcaseBadge.textContent = `PixelSlim ${release.tag_name}`;
          }
        }
      })
      .catch(() => {
        // Keep static fallback href
      });
  }
})();
