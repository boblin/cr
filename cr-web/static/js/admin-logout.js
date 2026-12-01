/* Administrator logout button (#803).
 *
 * Shown only while the `cr_admin_ui` hint cookie exists. It is set together
 * with the signed HttpOnly session cookie after a successful /admin login and
 * cleared on logout. The hint grants nothing; the server checks the signed
 * cookie. Anonymous visitors get no extra markup.
 */
(function () {
    if (!/(?:^|;\s*)cr_admin_ui=1(?:;|$)/.test(document.cookie)) return;

    function mount() {
        var host = document.querySelector('.site-header-compact .header-flex');
        if (!host || document.getElementById('admin-logout-form')) return;

        var style = document.createElement('style');
        style.textContent =
            '#admin-logout-form{margin:0 0 0 0.75rem;flex:0 0 auto;}' +
            '#admin-logout-form button{font:inherit;font-size:0.85rem;cursor:pointer;' +
            'padding:0.35rem 0.8rem;border-radius:6px;border:1px solid #D7141A;' +
            'background:#fff;color:#D7141A;white-space:nowrap;}' +
            '#admin-logout-form button:hover,#admin-logout-form button:focus-visible{' +
            'background:#D7141A;color:#fff;}';
        document.head.appendChild(style);

        var form = document.createElement('form');
        form.id = 'admin-logout-form';
        form.method = 'post';
        form.action = '/odhlasit';

        var next = document.createElement('input');
        next.type = 'hidden';
        next.name = 'next';
        next.value = location.pathname + location.search;
        form.appendChild(next);

        var button = document.createElement('button');
        button.type = 'submit';
        button.textContent = 'Odhlásit';
        button.title = 'Odhlásit z administrace';
        form.appendChild(button);

        host.appendChild(form);
    }

    if (document.readyState === 'loading') {
        document.addEventListener('DOMContentLoaded', mount);
    } else {
        mount();
    }
})();
