// On a narrow screen the open contents menu closes on Escape or a tap outside it.
(function () {
  function openToggle() {
    const box = document.getElementById("mdbook-sidebar-toggle-anchor");
    const narrow = window.matchMedia("(max-width: 1080px)").matches;
    return narrow && box && box.checked ? document.getElementById("mdbook-sidebar-toggle") : null;
  }
  document.addEventListener("keydown", (event) => {
    const toggle = openToggle();
    if (event.key === "Escape" && toggle) toggle.click();
  });
  document.addEventListener("click", (event) => {
    const toggle = openToggle();
    if (toggle && !event.target.closest("#mdbook-sidebar, #mdbook-sidebar-toggle, #mdbook-sidebar-toggle-anchor")) {
      event.preventDefault();
      toggle.click();
    }
  });
})();
