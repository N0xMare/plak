// The token goes into the login request's body and nowhere else.
const form = document.querySelector("form");
const token = form.querySelector("input");
const button = form.querySelector("button");
const error = form.querySelector("p");

form.addEventListener("submit", async event => {
    event.preventDefault();
    button.disabled = true;
    error.textContent = "";
    const reply = await fetch("/auth/login", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ token: token.value.trim() }),
    }).catch(() => null);
    token.value = "";
    if (reply?.ok) return location.reload();
    error.textContent = reply?.status === 401 ? "That token is not valid."
        : reply?.status === 403 ? "That token cannot sign in. Use a device token."
        : "Could not sign in. Try again.";
    button.disabled = false;
    token.focus();
});

// The policy allows no inline style, and a stylesheet would be a third file.
const style = new CSSStyleSheet();
style.replaceSync(`
    body { display: grid; place-items: center; min-height: 100vh; margin: 0; font: 16px/1.5 system-ui, sans-serif; }
    form { display: grid; gap: 12px; width: min(20rem, 100vw - 32px); }
    h1, p { margin: 0; }
    h1 { font-size: 1.25rem; }
    p { min-height: 3em; }
    input, button { padding: 8px 12px; font: inherit; }
`);
document.adoptedStyleSheets = [style];
