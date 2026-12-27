(() => {
  const I18N = {
    ru: {
      "nav.features": "Возможности",
      "nav.android": "Android 13 / 17",
      "nav.download": "Скачать",
      "hero.title": "Android-эмулятор для Linux",
      "hero.lead": "Запускает Android 13 и 17 на KVM с аппаратным ускорением графики. Один файл AppImage без root и установки QEMU.",
      "hero.dl": "Скачать AppImage",
      "hero.cli": "Установить через терминал",
      "hero.copy": "Копировать",
      "hero.copied": "Скопировано",
      "slide.0": "Android 17 — рабочий стол",
      "slide.1": "Android 17 — список приложений",
      "slide.2": "Android 13 — рабочий стол",
      "slide.3": "Окно эмулятора — тёмная тема",
      "slide.4": "Окно эмулятора — светлая тема",
      "feat.title": "Возможности эмулятора",
      "f1.t": "Android 13 и Android 17",
      "f1.d": "Выбор версии системы при первом запуске или отдельно для каждого окна. Готовые образы загружаются сразу с проверкой SHA\u2011256.",
      "f2.t": "Графика и ввод",
      "f2.d": "Прямой вывод кадров через DMABUF в GTK4/Wayland, мультитач, относительный захват мыши и выбор частоты обновления.",
      "f3.t": "Клавиатура и управление",
      "f3.d": "Редактор экранных кнопок, макросы, поддержка геймпадов и ввод текста в активной системной раскладке без экранной клавиатуры.",
      "f4.t": "Прямая установка пакетов",
      "f4.d": "Перетаскивайте APK, XAPK, APKM и OBB прямо в окно эмулятора — пакеты устанавливаются напрямую, даже если отладка отключена.",
      "f5.t": "Мультиинстансы",
      "f5.d": "Независимые окна с отдельными профилями устройств, клонирование дисков, синхронизация действий и экономичный режим.",
      "f6.t": "Всё в одном AppImage",
      "f6.d": "Патченный QEMU 11.1.4, virglrenderer 1.3.0 и прошивки уже внутри. Без системных пакетов и прав root.",
      "and.title": "Две версии Android",
      "and.k1": "Система и ядро",
      "and.k2": "Графика",
      "and.k3": "Трансляция ARM",
      "and.k4": "Готовый образ",
      "a13.v1": "BlissOS 16.9.7 · GKI 6.1",
      "a13.v2": "VirGL (OpenGL ES 3.2) · DMABUF",
      "a13.v3": "ARM32 и ARM64 (Teto / NDK)",
      "a13.v4": "796 МБ · Google Play встроен",
      "a17.v1": "BlissOS 20.2 · GKI 6.12",
      "a17.v2": "Mesa Venus (Vulkan 1.4) + OpenGL ES",
      "a17.v3": "ARM64 dual-bridge (правила по приложениям)",
      "a17.v4": "2.7 ГБ · Google Play встроен",
      "dl.title": "Скачать QemuPlay v0.1.0",
      "dl.note": "Linux x86_64 с поддержкой /dev/kvm.",
      "dl.btn": "Скачать AppImage",
      "dl.gh": "Все релизы",
      "dl.kvm": "Для доступа к KVM без root выполните один раз и перезайдите:",
      "foot.releases": "Релизы",
      "foot.images": "Образы A13 / A17",
      "foot.issues": "Сообщить о баге"
    },
    en: {
      "nav.features": "Features",
      "nav.android": "Android 13 / 17",
      "nav.download": "Download",
      "hero.title": "Android emulator for Linux",
      "hero.lead": "Runs Android 13 and 17 on KVM with hardware-accelerated graphics. Single AppImage with no root or host QEMU setup.",
      "hero.dl": "Download AppImage",
      "hero.cli": "Install via terminal",
      "hero.copy": "Copy",
      "hero.copied": "Copied",
      "slide.0": "Android 17 — Desktop",
      "slide.1": "Android 17 — App drawer",
      "slide.2": "Android 13 — Desktop",
      "slide.3": "Emulator window — Dark theme",
      "slide.4": "Emulator window — Light theme",
      "feat.title": "Emulator capabilities",
      "f1.t": "Android 13 & Android 17",
      "f1.d": "Pick the Android version on first launch or per instance. Prebuilt images download ready to boot with SHA\u2011256 verification.",
      "f2.t": "Graphics & Input",
      "f2.d": "Direct DMABUF scanout in GTK4/Wayland, multitouch, relative mouse lock, and configurable frame pacing.",
      "f3.t": "Keyboard & Controls",
      "f3.d": "Visual on-screen controls editor, macros, gamepad support, and native host keyboard layouts without the soft-IME bar.",
      "f4.t": "Direct Package Install",
      "f4.d": "Drop APK, XAPK, APKM, and OBB files straight into the emulator window — installs directly even with ADB disabled.",
      "f5.t": "Multi-Instance",
      "f5.d": "Separate windows with custom device profiles, disk cloning, action sync across instances, and Eco Mode.",
      "f6.t": "Self-Contained AppImage",
      "f6.d": "Bundles patched QEMU 11.1.4, virglrenderer 1.3.0, and BIOS firmware in one executable. No host packages or root required.",
      "and.title": "Two Android versions",
      "and.k1": "System & Kernel",
      "and.k2": "Graphics",
      "and.k3": "ARM Translation",
      "and.k4": "Prebuilt Image",
      "a13.v1": "BlissOS 16.9.7 · GKI 6.1",
      "a13.v2": "VirGL (OpenGL ES 3.2) · DMABUF",
      "a13.v3": "ARM32 & ARM64 (Teto / NDK)",
      "a13.v4": "796 MB · Google Play included",
      "a17.v1": "BlissOS 20.2 · GKI 6.12",
      "a17.v2": "Mesa Venus (Vulkan 1.4) + OpenGL ES",
      "a17.v3": "ARM64 dual-bridge (per-app rules)",
      "a17.v4": "2.7 GB · Google Play included",
      "dl.title": "Download QemuPlay v0.1.0",
      "dl.note": "Linux x86_64 with /dev/kvm support.",
      "dl.btn": "Download AppImage",
      "dl.gh": "All Releases",
      "dl.kvm": "For rootless KVM access, run once and re-login:",
      "foot.releases": "Releases",
      "foot.images": "A13 / A17 Images",
      "foot.issues": "Report Issue"
    }
  };

  let lang = "ru";
  let theme = "dark";
  let slideIndex = 0;
  let androidVer = "a17";

  const root = document.documentElement;
  const track = document.getElementById("carousel-track");
  const slideLabel = document.getElementById("carousel-label");
  const dots = Array.from(document.querySelectorAll(".carousel-dot"));
  const totalSlides = dots.length;
  const langBtn = document.getElementById("lang-toggle");
  const themeBtn = document.getElementById("theme-toggle");
  const sunIcon = document.getElementById("theme-icon-sun");
  const moonIcon = document.getElementById("theme-icon-moon");
  const cliToggle = document.getElementById("hero-cli-toggle");
  const heroCli = document.getElementById("hero-cli");

  function renderSlide() {
    if (track) track.style.transform = `translate3d(-${slideIndex * 100}%, 0, 0)`;
    dots.forEach((d, idx) => d.setAttribute("aria-selected", idx === slideIndex ? "true" : "false"));
    if (slideLabel) slideLabel.textContent = I18N[lang][`slide.${slideIndex}`] || "";
  }

  function goSlide(next) {
    slideIndex = (next + totalSlides) % totalSlides;
    renderSlide();
  }

  function renderAndroid() {
    const dict = I18N[lang];
    document.querySelectorAll(".seg-btn").forEach((b) => {
      b.setAttribute("aria-selected", b.dataset.ver === androidVer ? "true" : "false");
    });
    for (let i = 1; i <= 4; i++) {
      const el = document.getElementById(`and-v${i}`);
      if (el) el.textContent = dict[`${androidVer}.v${i}`] || "";
    }
  }

  function applyTexts() {
    const dict = I18N[lang];
    root.lang = lang;
    document.querySelectorAll("[data-i18n]").forEach((el) => {
      const key = el.getAttribute("data-i18n");
      if (dict[key]) el.textContent = dict[key];
    });
    if (langBtn) langBtn.textContent = lang === "ru" ? "EN" : "RU";
    renderSlide();
    renderAndroid();
  }

  function applyTheme(next) {
    theme = next;
    root.setAttribute("data-theme", theme);
    if (sunIcon && moonIcon) {
      sunIcon.style.display = theme === "dark" ? "block" : "none";
      moonIcon.style.display = theme === "light" ? "block" : "none";
    }
    if (themeBtn) themeBtn.setAttribute("aria-label", theme === "dark" ? "Light theme" : "Dark theme");
  }

  document.getElementById("carousel-prev")?.addEventListener("click", () => goSlide(slideIndex - 1));
  document.getElementById("carousel-next")?.addEventListener("click", () => goSlide(slideIndex + 1));
  document.getElementById("carousel-prev-sm")?.addEventListener("click", () => goSlide(slideIndex - 1));
  document.getElementById("carousel-next-sm")?.addEventListener("click", () => goSlide(slideIndex + 1));
  dots.forEach((dot, idx) => dot.addEventListener("click", () => goSlide(idx)));

  document.getElementById("carousel-stage")?.addEventListener("keydown", (e) => {
    if (e.key === "ArrowLeft") { e.preventDefault(); goSlide(slideIndex - 1); }
    if (e.key === "ArrowRight") { e.preventDefault(); goSlide(slideIndex + 1); }
  });
  let touchStartX = null;
  document.getElementById("carousel-stage")?.addEventListener("touchstart", (e) => {
    touchStartX = e.changedTouches[0].clientX;
  }, { passive: true });
  document.getElementById("carousel-stage")?.addEventListener("touchend", (e) => {
    if (touchStartX === null) return;
    const dx = e.changedTouches[0].clientX - touchStartX;
    touchStartX = null;
    if (Math.abs(dx) > 40) goSlide(dx < 0 ? slideIndex + 1 : slideIndex - 1);
  }, { passive: true });

  document.querySelectorAll(".seg-btn").forEach((btn) => {
    btn.addEventListener("click", () => {
      androidVer = btn.dataset.ver || "a17";
      renderAndroid();
    });
  });

  langBtn?.addEventListener("click", () => {
    lang = lang === "ru" ? "en" : "ru";
    applyTexts();
  });

  themeBtn?.addEventListener("click", () => {
    applyTheme(theme === "dark" ? "light" : "dark");
  });

  cliToggle?.addEventListener("click", () => {
    const isOpen = heroCli?.classList.toggle("open");
    cliToggle.setAttribute("aria-expanded", isOpen ? "true" : "false");
  });

  document.querySelectorAll(".copy-btn").forEach((btn) => {
    btn.addEventListener("click", async () => {
      const cmd = btn.dataset.cmd || "";
      try {
        await navigator.clipboard.writeText(cmd);
      } catch (_) {
        const ta = document.createElement("textarea");
        ta.value = cmd;
        document.body.appendChild(ta);
        ta.select();
        document.execCommand("copy");
        document.body.removeChild(ta);
      }
      btn.dataset.copied = "true";
      btn.textContent = I18N[lang]["hero.copied"];
      setTimeout(() => {
        btn.dataset.copied = "false";
        btn.textContent = I18N[lang]["hero.copy"];
      }, 1800);
    });
  });

  const params = new URLSearchParams(window.location.search);
  if (params.get("lang") === "en") lang = "en";
  if (params.get("theme") === "light") theme = "light";
  if (params.get("slide")) {
    const idx = parseInt(params.get("slide"), 10);
    if (!Number.isNaN(idx) && idx >= 0 && idx < totalSlides) slideIndex = idx;
  }
  if (params.get("android") === "a13") androidVer = "a13";
  if (params.get("cli") === "1") {
    heroCli?.classList.add("open");
    cliToggle?.setAttribute("aria-expanded", "true");
  }

  applyTheme(theme);
  applyTexts();
})();
