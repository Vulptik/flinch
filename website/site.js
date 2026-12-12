(() => {
  "use strict";

  const motionQuery = window.matchMedia("(prefers-reduced-motion: reduce)");
  const reducedMotion = () => motionQuery.matches;
  const onMotionChange = (listener) => motionQuery.addEventListener("change", listener);

  /**
   * The desktop system the visitor browses from, or null for phones, tablets, Chromebooks and
   * anything unknown, which keep the Windows defaults the page is written with.
   */
  function visitorPlatform(userAgent = navigator.userAgent, touchPoints = navigator.maxTouchPoints) {
    if (/Windows NT/i.test(userAgent)) return "windows";
    if (/Android|CrOS|iPhone|iPad|iPod/i.test(userAgent)) return null;
    // iPadOS asks for desktop pages as a Mac; only a Mac has no touch screen.
    if (/Macintosh/i.test(userAgent)) return touchPoints > 1 ? null : "mac";
    if (/Linux|X11/i.test(userAgent)) return "linux";
    return null;
  }
  const platform = visitorPlatform();

  /** Shows one system's download buttons and notes, and offers the other two. */
  function showDownloads(choice) {
    for (const block of document.querySelectorAll("[data-platform]")) {
      block.hidden = block.dataset.platform !== choice;
    }
    for (const link of document.querySelectorAll("[data-show]")) {
      link.hidden = link.dataset.show === choice;
    }
  }
  if (platform) showDownloads(platform);
  document.addEventListener("click", (event) => {
    const link = event.target instanceof Element && event.target.closest("[data-show]");
    if (!link) return;
    event.preventDefault();
    showDownloads(link.dataset.show);
  });

  // The page names Windows keys; a Mac gets its own.
  if (platform === "mac") {
    for (const label of document.querySelectorAll("[data-find-key]")) label.textContent = "⌘F";
    for (const label of document.querySelectorAll("[data-alt-key]")) label.textContent = "Option";
  }

  /** Calls `update(true)` while the element intersects the viewport and the tab is visible. */
  function watchOnScreen(element, update) {
    let visible = false;
    let last = null;
    const emit = () => {
      const next = visible && !document.hidden;
      if (next === last) return;
      last = next;
      update(next);
    };
    new IntersectionObserver(([entry]) => {
      visible = entry.isIntersecting;
      emit();
    }).observe(element);
    document.addEventListener("visibilitychange", emit);
  }

  // Reveal: content fades in with CSS alone. Below the fold, it waits for scrolling.
  if (!reducedMotion()) {
    for (const element of document.querySelectorAll(".reveal")) {
      if (element.getBoundingClientRect().top < window.innerHeight - 60) continue;
      element.dataset.waiting = "";
      const observer = new IntersectionObserver(
        ([entry]) => {
          if (!entry.isIntersecting) return;
          delete element.dataset.waiting;
          observer.disconnect();
        },
        { rootMargin: "-60px" },
      );
      observer.observe(element);
    }
  }

  // A word framed like a Flinch selection, labelled with its real rendered size in pixels.
  for (const element of document.querySelectorAll("[data-selected]")) {
    const badge = element.querySelector(".sel-badge");
    new ResizeObserver(([entry]) => {
      const box = entry.borderBoxSize && entry.borderBoxSize[0];
      if (!box || !badge) return;
      const ratio = window.devicePixelRatio || 1;
      badge.textContent = `${Math.round(box.inlineSize * ratio)} × ${Math.round(box.blockSize * ratio)}`;
    }).observe(element);
    const reveal = new IntersectionObserver(
      ([entry]) => {
        if (!entry.isIntersecting) return;
        element.dataset.shown = "";
        reveal.disconnect();
      },
      { rootMargin: "0px 0px -15% 0px" },
    );
    reveal.observe(element);
  }

  // Hero logo: a port of the installer's opening animation (crates/installer/src/motion.rs),
  // without its docking move. Same timings, curves and bolt perimeter, so both play identically.
  const logo = document.querySelector("[data-logo]");
  if (logo) {
    const EMPTY_MS = 300;
    const FADE_IN_MS = 400;
    // The logo is settled once docking would begin (t = 0.48).
    const END_MS = EMPTY_MS + FADE_IN_MS + (0.48 - 0.055) * 2500;
    const PERIMETER = 636.69745;
    const mix = (a, b, t) => a + (b - a) * t;
    const segment = (t, a, b) => Math.min(1, Math.max(0, (t - a) / (b - a)));
    /** cubic-bezier(x1, y1, x2, y2) at progress t, solved with a fixed bisection budget. */
    const curve = (t, x1, y1, x2, y2) => {
      const axis = (s, a, b) => 3 * (1 - s) ** 2 * s * a + 3 * (1 - s) * s * s * b + s ** 3;
      let lo = 0;
      let hi = 1;
      for (let i = 0; i < 20; i++) {
        const mid = (lo + hi) / 2;
        if (axis(mid, x1, x2) < t) lo = mid;
        else hi = mid;
      }
      return axis((lo + hi) / 2, y1, y2);
    };

    const [bolt, arrow, energy] = logo.querySelectorAll("path");
    const draw = (ms) => {
      const elapsed = Math.max(0, Math.min(ms, END_MS) - EMPTY_MS);
      const t =
        elapsed <= FADE_IN_MS
          ? (elapsed / FADE_IN_MS) * 0.055
          : Math.min(1, 0.055 + (elapsed - FADE_IN_MS) / 2500);
      const strike = curve(segment(t, 0.055, 0.19), 0.6, 0, 1, 0.6);
      const settle = curve(segment(t, 0.19, 0.27), 0.16, 1, 0.3, 1);
      const snap = curve(segment(t, 0.17, 0.28), 0.16, 1, 0.3, 1);
      const arrowSettle = curve(segment(t, 0.28, 0.38), 0.2, 0.7, 0.3, 1);
      const [boltX, boltY] =
        t < 0.19
          ? [mix(78, -3, strike), mix(-130, 5, strike)]
          : [mix(-3, 0, settle), mix(5, 0, settle)];
      const [arrowX, arrowScale] =
        t < 0.28
          ? [mix(-62, 13, snap), mix(0.72, 1.06, snap)]
          : [mix(13, 0, arrowSettle), mix(1.06, 1, arrowSettle)];
      let energyOffset;
      let energyOpacity;
      if (t < 0.19) {
        [energyOffset, energyOpacity] = [1, 0];
      } else if (t < 0.23) {
        const s = segment(t, 0.19, 0.23);
        [energyOffset, energyOpacity] = [mix(1, 0.9, s), mix(0, 0.9, s)];
      } else if (t < 0.43) {
        const s = segment(t, 0.23, 0.43);
        [energyOffset, energyOpacity] = [mix(0.9, 0, s), mix(0.9, 0.65, s)];
      } else {
        const s = segment(t, 0.43, 0.48);
        [energyOffset, energyOpacity] = [mix(0, -0.1, s), mix(0.65, 0, s)];
      }
      bolt.setAttribute("opacity", segment(t, 0, 0.055));
      bolt.setAttribute("transform", `translate(${boltX} ${boltY})`);
      arrow.setAttribute("opacity", snap);
      arrow.setAttribute(
        "transform",
        `translate(${arrowX} 0) translate(200 128) scale(${arrowScale} 1) translate(-200 -128)`,
      );
      energy.setAttribute("stroke-dashoffset", energyOffset * PERIMETER);
      energy.setAttribute("opacity", energyOpacity);
    };

    let frame = 0;
    if (reducedMotion()) {
      draw(END_MS);
    } else {
      let start = null;
      let position = 0;
      let previous = 0;
      const tick = (now) => {
        // Like the installer's PlaybackClock: a stalled frame stretches playback, never skips it.
        if (start === null) start = now;
        else position += Math.min(now - previous, 32);
        previous = now;
        draw(position);
        if (position < END_MS) frame = requestAnimationFrame(tick);
      };
      frame = requestAnimationFrame(tick);
    }
    onMotionChange(() => {
      if (!reducedMotion()) return;
      cancelAnimationFrame(frame);
      draw(END_MS);
    });
  }

  // Trailer: plays muted while visible. Reduced motion shows the poster with controls instead.
  const trailer = document.querySelector("[data-trailer]");
  if (trailer) {
    const video = trailer.querySelector("video");
    const toggle = trailer.querySelector("[data-trailer-toggle]");
    const icon = toggle.querySelector("path");
    let onScreen = false;
    let paused = false;
    let playing = false;
    const sync = () => {
      const reduced = reducedMotion();
      video.controls = reduced;
      toggle.hidden = reduced;
      toggle.setAttribute("aria-label", paused ? "Play the trailer" : "Pause the trailer");
      icon.setAttribute("d", paused ? "M4 2.5v11l9-5.5z" : "M4 2.5h2.8v11H4zM9.2 2.5H12v11H9.2z");
      const next = onScreen && !reduced && !paused;
      if (next === playing) return;
      playing = next;
      if (!next) {
        video.pause();
        return;
      }
      video.play().catch((error) => {
        // Scrolling away interrupts a pending play; that's not a refusal.
        if (error && error.name === "AbortError") return;
        // Autoplay can still be refused (data saver, policy); the poster stays up then.
        paused = true;
        sync();
      });
    };
    toggle.addEventListener("click", () => {
      paused = !paused;
      sync();
    });
    watchOnScreen(video, (visible) => {
      onScreen = visible;
      sync();
    });
    onMotionChange(sync);
    sync();
  }

  // Capture cards play their real flow while a mouse hovers them.
  const cardVideos = [...document.querySelectorAll("[data-capture-card] video")];
  const syncCardVideos = () => {
    for (const video of cardVideos) video.hidden = reducedMotion();
  };
  for (const video of cardVideos) {
    const card = video.closest("[data-capture-card]");
    card.addEventListener("pointerenter", (event) => {
      if (event.pointerType !== "mouse" || reducedMotion()) return;
      video.play().catch(() => undefined);
    });
    card.addEventListener("pointerleave", () => {
      video.pause();
      video.currentTime = 0;
    });
  }
  onMotionChange(syncCardVideos);
  syncCardVideos();

  // Closing headline: one word changes under a fixed line, looping while it's on screen.
  const ready = document.querySelector("[data-ready]");
  if (ready) {
    const WORDS = ["clip", "bug", "boss fight", "best play"];
    const HOLD_MS = 1800;
    const word = ready.querySelector(".ready-word");
    let index = 0;
    let onScreen = false;
    let timer = 0;
    const show = (next) => {
      index = next;
      word.textContent = `${WORDS[index]}.`;
      delete word.dataset.changed;
      void word.offsetWidth;
      word.dataset.changed = "";
    };
    const schedule = () => {
      window.clearTimeout(timer);
      if (reducedMotion()) {
        if (index !== WORDS.length - 1) show(WORDS.length - 1);
        return;
      }
      if (!onScreen) return;
      timer = window.setTimeout(() => {
        show((index + 1) % WORDS.length);
        schedule();
      }, HOLD_MS);
    };
    watchOnScreen(ready, (visible) => {
      onScreen = visible;
      schedule();
    });
    onMotionChange(schedule);
    schedule();
  }

  // Shortcut deck: the rows cycle on a timer while visible and not hovered or focused. Real keys
  // light up the matching keycaps; PrtSc picks the row its modifiers point to.
  const deck = document.querySelector("[data-deck]");
  if (deck) {
    const CYCLE_MS = 4200;
    const rows = [...deck.querySelectorAll("[data-row]")];
    const scene = deck.querySelector("[data-scene]");
    // Each system's default shortcuts (src/config/defaults.rs); the page is written with Windows'.
    const DECK_KEYS = {
      mac: {
        area: ["⇧", "⌘", "2"],
        annotate: ["Hold", "⌥"],
        full: ["⇧", "⌘", "1"],
        window: ["⇧", "⌘", "7"],
      },
      linux: {
        area: ["Ctrl", "PrtSc"],
        annotate: ["Hold", "Alt"],
        full: ["Ctrl", "Shift", "PrtSc"],
        window: ["Ctrl", "Alt", "PrtSc"],
      },
    };
    const layout = DECK_KEYS[platform];
    if (layout) {
      for (const row of rows) {
        const holder = row.querySelector(".deck-key").parentElement;
        holder.replaceChildren(
          ...layout[row.dataset.row].map((label, index) => {
            const key = document.createElement("kbd");
            key.className = label === "Hold" ? "deck-key deck-word" : "deck-key";
            key.style.animationDelay = `${120 + index * 140}ms`;
            key.textContent = label;
            return key;
          }),
        );
      }
    }
    const keys = [...deck.querySelectorAll(".deck-key")];
    const ROW_ON = ["border-zinc-700", "bg-[#18181b]"];
    const ROW_OFF = ["border-transparent", "hover:border-zinc-800", "hover:bg-[#151517]"];
    const TITLE_ON = ["text-white"];
    const TITLE_OFF = ["text-zinc-400", "group-hover:text-zinc-200"];
    const pressed = new Set();
    let active = 0;
    let onScreen = false;
    let hold = false;
    let timer = null;

    const syncTimer = () => {
      if (!timer) return;
      if (onScreen && !hold && !reducedMotion()) delete timer.dataset.paused;
      else timer.dataset.paused = "";
    };

    const select = (next) => {
      active = next;
      for (const key of keys) key.classList.remove("deck-press");
      void deck.offsetWidth;
      rows.forEach((row, index) => {
        const current = index === active;
        const title = row.querySelector("[data-row-title]");
        row.setAttribute("aria-pressed", String(current));
        row.classList.remove(...(current ? ROW_OFF : ROW_ON));
        row.classList.add(...(current ? ROW_ON : ROW_OFF));
        title.classList.remove(...(current ? TITLE_OFF : TITLE_ON));
        title.classList.add(...(current ? TITLE_ON : TITLE_OFF));
        if (current) {
          for (const key of row.querySelectorAll(".deck-key")) key.classList.add("deck-press");
        }
      });
      if (timer) timer.remove();
      timer = document.createElement("span");
      timer.className = "deck-timer";
      timer.setAttribute("aria-hidden", "true");
      timer.style.animationDuration = `${CYCLE_MS}ms`;
      timer.addEventListener("animationend", () => select((active + 1) % rows.length));
      rows[active].append(timer);
      syncTimer();
      scene.innerHTML = sceneMarkup(rows[active].dataset.row);
    };

    const paintPressed = () => {
      for (const key of keys) {
        if (pressed.has(key.textContent)) key.dataset.pressed = "";
        else delete key.dataset.pressed;
      }
    };
    // Modifier keys by the label their keycap shows.
    const MODIFIERS =
      platform === "mac"
        ? { Shift: "⇧", Meta: "⌘", Alt: "⌥" }
        : { Control: "Ctrl", Alt: "Alt", Shift: "Shift" };
    // A Mac shortcut ends on a digit; with Shift held `key` is a symbol, so the code names it.
    const MAC_DIGITS = { Digit2: 0, Digit1: 2, Digit7: 3 };
    // Which row PrtSc picks: Windows tells them apart by one modifier, Linux keeps Ctrl on all.
    const printRow = (event) => {
      if (platform === "linux") {
        if (!event.ctrlKey) return null;
        return event.shiftKey ? 2 : event.altKey ? 3 : 0;
      }
      return event.ctrlKey ? 0 : event.altKey ? 3 : event.shiftKey ? 2 : null;
    };
    window.addEventListener("keydown", (event) => {
      if (!onScreen) return;
      // macOS sends no keyup for a key pressed while ⌘ is down, so a Mac shortcut acts here.
      if (platform === "mac" && event.metaKey && event.shiftKey && event.code in MAC_DIGITS) {
        select(MAC_DIGITS[event.code]);
        return;
      }
      const key = MODIFIERS[event.key];
      if (!key) return;
      pressed.add(key);
      paintPressed();
    });
    window.addEventListener("keyup", (event) => {
      if (event.key === "PrintScreen" && platform !== "mac") {
        const row = printRow(event);
        if (onScreen && row !== null) select(row);
        return;
      }
      if (pressed.delete(MODIFIERS[event.key])) paintPressed();
    });
    window.addEventListener("blur", () => {
      pressed.clear();
      paintPressed();
    });

    rows.forEach((row, index) => row.addEventListener("click", () => select(index)));
    const setHold = (value) => {
      hold = value;
      syncTimer();
    };
    deck.addEventListener("pointerenter", () => setHold(true));
    deck.addEventListener("pointerleave", () => setHold(false));
    deck.addEventListener("focusin", () => setHold(true));
    deck.addEventListener("focusout", () => setHold(false));
    watchOnScreen(deck, (visible) => {
      onScreen = visible;
      syncTimer();
    });
    onMotionChange(syncTimer);
    select(0);
  }

  // The deck's mini desktop and the Flinch overlay each shortcut draws over it.
  function sceneMarkup(mode) {
    const front = { x: 232, y: 92, width: 220, height: 170 };
    const area = { x: 38, y: 52, width: 186, height: 154 };
    const box = (r) => `x="${r.x}" y="${r.y}" width="${r.width}" height="${r.height}"`;
    const badge = (x, y, label) =>
      `<g class="deck-badge" transform="translate(${x} ${y})">` +
      `<rect x="-42" width="84" height="22" rx="6" fill="#141416" stroke="#2e2e33"/>` +
      `<text y="15" font-size="11" font-weight="600" fill="#fff" text-anchor="middle">${label}</text></g>`;
    const id = `mini-${mode}`;
    const hole =
      mode === "area"
        ? `<rect ${box(area)} class="deck-grow" fill="#000"/>`
        : mode === "annotate"
          ? `<rect ${box(area)} fill="#000"/>`
          : mode === "window"
            ? `<rect ${box(front)} rx="6" fill="#000"/>`
            : "";
    const cards = [0, 1, 2]
      .map(
        (i) =>
          `<rect x="${48 + i * 58}" y="108" width="48" height="40" rx="5" fill="#fff" stroke="#94a3b8"/>`,
      )
      .join("");
    const lines = [76, 60, 70, 48]
      .map(
        (width, i) =>
          `<rect x="48" y="${170 + i * 14}" width="${width}" height="6" rx="3" fill="#cbd5e1"/>`,
      )
      .join("");
    const desktop =
      `<rect width="480" height="300" fill="#1b1b1e"/>` +
      `<g><rect x="24" y="22" width="300" height="214" rx="6" fill="#f1f5f9"/>` +
      `<rect x="24" y="22" width="300" height="20" rx="6" fill="#fff"/>` +
      `<circle cx="36" cy="32" r="3" fill="#cbd5e1"/>` +
      `<rect x="48" y="62" width="120" height="10" rx="3" fill="#1e293b"/>` +
      `<rect x="48" y="80" width="80" height="6" rx="3" fill="#94a3b8"/>` +
      cards +
      `<path d="M96 128h10M154 128h10" stroke="#64748b" stroke-width="2"/>` +
      lines +
      `</g><g><rect ${box(front)} rx="6" fill="#fafafa"/>` +
      `<rect x="${front.x}" y="${front.y}" width="${front.width}" height="20" rx="6" fill="#e4e4e7"/>` +
      `<rect x="${front.x + 14}" y="${front.y + 34}" width="120" height="22" rx="11" fill="#e4e4e7"/>` +
      `<rect x="${front.x + 86}" y="${front.y + 66}" width="120" height="22" rx="11" fill="#d92f2f"/>` +
      `<rect x="${front.x + 14}" y="${front.y + 98}" width="96" height="22" rx="11" fill="#e4e4e7"/>` +
      `<rect x="${front.x + 10}" y="${front.y + 140}" width="200" height="20" rx="10" fill="#fff" stroke="#e4e4e7"/>` +
      `</g><rect y="284" width="480" height="16" fill="#0f0f11"/>` +
      `<rect x="226" y="288" width="28" height="8" rx="2" fill="#3f3f46"/>`;
    const veil =
      mode === "full"
        ? ""
        : `<rect width="480" height="300" fill="#000" mask="url(#${id})" class="deck-veil"/>`;
    let overlay = "";
    if (mode === "area") {
      overlay =
        `<g><rect ${box(area)} fill="none" stroke="#ef4444" stroke-width="1.5" vector-effect="non-scaling-stroke" class="deck-grow"/>` +
        badge(area.x + area.width / 2, area.y - 30, "558 × 462") +
        `</g>`;
    } else if (mode === "annotate") {
      const swatches = [0, 1, 2, 3, 4, 5]
        .map(
          (i) =>
            `<circle cx="${81 + i * 20}" cy="225" r="3.5" fill="${i === 2 ? "#ef4444" : "#a1a1aa"}"/>`,
        )
        .join("");
      overlay =
        `<g><rect ${box(area)} fill="none" stroke="#ef4444" stroke-width="1.5"/>` +
        `<g fill="none" stroke="#ef4444" stroke-width="3" stroke-linecap="round" stroke-linejoin="round">` +
        `<rect x="158" y="102" width="60" height="52" pathLength="1" class="deck-draw"/>` +
        `<path d="M166 187 Q172 174 188 158" pathLength="1" class="deck-draw2"/>` +
        `<path d="M177 158h11v11" pathLength="1" class="deck-draw3"/></g>` +
        `<text x="166" y="201" text-anchor="middle" font-size="13" font-weight="600" fill="#ef4444" class="deck-type">Look here</text>` +
        `<g class="deck-pop"><circle cx="158" cy="102" r="9" fill="#ef4444" stroke="#fff" stroke-width="1.5"/>` +
        `<text x="158" y="106" font-size="11" font-weight="700" fill="#fff" text-anchor="middle">1</text></g>` +
        `<g class="deck-rise"><rect x="67" y="214" width="128" height="22" rx="6" fill="#141416" stroke="#2e2e33"/>` +
        swatches +
        `</g></g>`;
    } else if (mode === "full") {
      overlay =
        `<g><rect width="480" height="300" fill="#fff" class="deck-flash"/>` +
        `<rect x="2" y="2" width="476" height="296" fill="none" stroke="#ef4444" stroke-width="3" class="deck-fade"/>` +
        badge(240, 130, "1920 × 1080") +
        `</g>`;
    } else if (mode === "window") {
      overlay =
        `<g><rect ${box(front)} rx="6" fill="none" stroke="#ef4444" stroke-width="2" class="deck-fade"/>` +
        badge(front.x + front.width / 2, front.y - 30, "660 × 510") +
        `</g>`;
    }
    return (
      `<svg viewBox="0 0 480 300" class="deck-scene block h-auto w-full rounded-xl">` +
      `<defs><mask id="${id}"><rect width="480" height="300" fill="#fff"/>${hole}</mask></defs>` +
      desktop +
      veil +
      overlay +
      `</svg>`
    );
  }

  // Copy buttons with inline feedback; aria-label names what each one copies.
  document.addEventListener("click", async (event) => {
    const button = event.target instanceof Element && event.target.closest("[data-copy]");
    if (!button || !button.dataset.copy) return;
    const feedback = button.querySelector("[aria-live]");
    try {
      await navigator.clipboard.writeText(button.dataset.copy);
      feedback.textContent = "Copied";
    } catch {
      feedback.textContent = "Copy failed";
    }
  });

  // On Windows the Store badge opens the Store app, with the web listing one link away.
  if (/Windows NT/i.test(navigator.userAgent)) {
    for (const link of document.querySelectorAll("[data-store]")) {
      link.href = "ms-windows-store://pdp/?ProductId=9MVHXWLW9N69";
      link.removeAttribute("target");
      link.removeAttribute("rel");
      link.setAttribute("aria-label", "Get Flinch in the Microsoft Store app");
    }
    for (const link of document.querySelectorAll("[data-store-browser]")) link.hidden = false;
  }

  // Every download button opens GitHub Releases until the latest release is known. Then the
  // Windows installer gains its size, checksum and version, and the macOS and Linux buttons
  // link straight to their file, with its size.
  if (document.querySelector("[data-installer-size]")) void describeLatestRelease();

  // The files a release carries, by the name the release workflow gives them.
  const ASSETS = {
    "mac-arm64": /^Flinch-\d+\.\d+\.\d+-arm64\.dmg$/,
    "mac-x86_64": /^Flinch-\d+\.\d+\.\d+-x86_64\.dmg$/,
    "linux-deb": /^flinch_\d+\.\d+\.\d+_amd64\.deb$/,
    "linux-rpm": /^flinch-\d+\.\d+\.\d+-\d+\.x86_64\.rpm$/,
    "linux-flatpak": /^flinch-\d+\.\d+\.\d+\.flatpak$/,
    "linux-tarball": /^flinch-\d+\.\d+\.\d+-x86_64\.tar\.gz$/,
  };
  const megabytes = (bytes) => `${(bytes / 1024 / 1024).toFixed(1)} MB`;

  async function describeLatestRelease() {
    let release;
    try {
      const response = await fetch("https://api.github.com/repos/Vulptik/flinch/releases/latest", {
        headers: { Accept: "application/vnd.github+json" },
      });
      // 404 means nothing is published yet; anything else is worth a note for whoever debugs.
      if (response.status === 404) return;
      if (!response.ok) throw new Error(`GitHub answered HTTP ${response.status}`);
      release = await response.json();
    } catch (error) {
      console.warn("Couldn't look up the latest Flinch release:", error);
      return;
    }
    const prefix = "https://github.com/Vulptik/flinch/releases/download/";
    const assets = (Array.isArray(release.assets) ? release.assets : []).filter(
      (asset) =>
        asset.state === "uploaded" &&
        typeof asset.browser_download_url === "string" &&
        asset.browser_download_url.startsWith(prefix),
    );
    const find = (pattern) => assets.find((asset) => pattern.test(asset.name));

    const installer = find(/^Flinch_\d+\.\d+\.\d+_x64-setup\.exe$/);
    if (installer) {
      const digest = typeof installer.digest === "string" ? installer.digest : "";
      const sha256 = /^sha256:[0-9a-f]{64}$/.test(digest) ? digest.slice("sha256:".length) : null;
      for (const label of document.querySelectorAll("[data-installer-size]")) {
        label.textContent = megabytes(installer.size);
        label.hidden = false;
      }
      if (sha256) {
        for (const row of document.querySelectorAll("[data-installer-hash]")) {
          const code = row.querySelector("[data-installer-hash-short]");
          code.textContent = `${sha256.slice(0, 12)}…${sha256.slice(-12)}`;
          code.title = sha256;
          row.querySelector("[data-copy]").dataset.copy = sha256;
          row.hidden = false;
        }
      }
    } else {
      console.warn(`Release ${release.tag_name} has no installer asset.`);
    }

    for (const [key, pattern] of Object.entries(ASSETS)) {
      const asset = find(pattern);
      if (!asset) continue;
      for (const link of document.querySelectorAll(`[data-asset="${key}"]`)) {
        link.href = asset.browser_download_url;
      }
      for (const label of document.querySelectorAll(`[data-asset-size="${key}"]`)) {
        label.textContent = megabytes(asset.size);
        label.hidden = false;
      }
    }

    if (/^v\d+\.\d+\.\d+$/.test(release.tag_name)) {
      for (const label of document.querySelectorAll("[data-version]")) {
        label.textContent = release.tag_name;
      }
    }
  }
})();
