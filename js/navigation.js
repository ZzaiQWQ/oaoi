function initNavigation() {
  const navItems = document.querySelectorAll('.nav-item');
  const pages = document.querySelectorAll('.page');

  const pageMap = {
    home: document.getElementById('pageHome'),
    servers: document.getElementById('pageServers'),
    download: document.getElementById('pageDownload'),
    settings: document.getElementById('pageSettings'),
    about: document.getElementById('pageAbout'),
    diy: document.getElementById('pageDiy'),
    instanceDetail: document.getElementById('pageInstanceDetail'),
  };

  navItems.forEach(item => {
    item.addEventListener('click', (e) => {
      e.preventDefault();

      navItems.forEach(n => n.classList.remove('active'));
      pages.forEach(p => p.classList.remove('active'));

      item.classList.add('active');

      const pageName = item.getAttribute('data-page');
      if (pageName !== 'download') window.invalidatePendingInstallDialog?.();
      if (pageName !== 'instanceDetail' && typeof window.closeOnlineModVersionModal === 'function') {
        window.closeOnlineModVersionModal();
      }
      if (pageMap[pageName]) {
        pageMap[pageName].classList.add('active');
      }
      if (pageName === 'download' || pageName === 'home') {
        if (typeof loadInstalledVersions === 'function') loadInstalledVersions();
      }
      if (pageName === 'download' && typeof window.ensureDownloadVersions === 'function') {
        window.ensureDownloadVersions();
      }

      const icon = item.querySelector('.nav-icon');
      if (icon) {
        icon.style.transform = 'scale(0.85)';
        setTimeout(() => {
          icon.style.transform = 'scale(1)';
        }, 150);
      }
    });
  });
}
