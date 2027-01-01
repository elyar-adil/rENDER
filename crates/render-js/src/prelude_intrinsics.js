// ECMAScript built-ins that are written in JavaScript. Every realm gets them:
// the page's realm before its first script (`JsRuntime::ensure_prelude`), and
// each realm that `CreateRealm` makes (`JsRuntime::create_realm`). The browser's
// own built-ins are in `prelude.js`, which only the page's realm runs.
(function (global) {
  var defineProperty = Object.defineProperty;

  // Annex B.2.2.15 and B.2.2.16: `trimLeft` and `trimRight` are the same
  // functions as `trimStart` and `trimEnd`.
  if (String.prototype.trimLeft === undefined) {
    defineProperty(String.prototype, 'trimLeft', {
      value: String.prototype.trimStart, writable: true, configurable: true, enumerable: false
    });
  }
  if (String.prototype.trimRight === undefined) {
    defineProperty(String.prototype, 'trimRight', {
      value: String.prototype.trimEnd, writable: true, configurable: true, enumerable: false
    });
  }

})(this);
