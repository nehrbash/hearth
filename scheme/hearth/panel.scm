(define-module (hearth panel)
  #:use-module (json)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-9)
  #:export (define-panel panel? panel-name panel-module panel-workers-declared
            panel-ref registered-panels panel-registry-reset!
            panel-hook panel-hook-ref
            panel-after-release! panel-release-begin! panel-release-actions
            panel-manifest-load! panel-manifest-names panel-manifest-reset!
            panel-manifest-unregistered panel-manifest-surface))

;; A panel module exports these hooks; each is resolved with module-ref on every
;; call, so redefining one in a live session takes effect immediately:
;;   make-panel NAME -> MODEL                       (required)
;;   panel-nodes MODEL -> nodes                     (required)
;;   panel-data MODEL, panel-tick! MODEL NOW-MS, panel-closed? MODEL,
;;   panel-message! MODEL WORKER MESSAGE SEND!, panel-activate! MODEL KEY SEND!,
;;   panel-input! MODEL MESSAGE CHANNEL EPOCH APPLIED SEQ SEND!,
;;   panel-worker-specs MODEL, panel-start! MODEL SEND!,
;;   panel-viewport! MODEL WIDTH HEIGHT, panel-leave! MODEL,
;;   panel-input-stale? MODEL MESSAGE               (all optional)

(define-record-type <panel>
  (make-panel-record name module workers)
  panel?
  (name panel-name) (module panel-module) (workers panel-workers-declared))

(define registry (make-hash-table))
(define manifest #f)
(define release-actions #f)

;; Runs THUNK once the panel has let go of the keyboard on its way out: a compositor
;; refuses to focus a window while an exclusive surface holds it. Outside a running
;; panel THUNK runs at once.
(define (panel-after-release! thunk)
  (if release-actions
      (set! release-actions (append release-actions (list thunk)))
      (thunk)))
(define (panel-release-begin!) (set! release-actions '()))
(define (panel-release-actions)
  (let ((actions (or release-actions '())))
    (set! release-actions #f)
    actions))

(define (key name)
  (cond ((symbol? name) (symbol->string name))
        ((string? name) name)
        (else (error "Panel name must be a symbol or string" name))))

(define (panel-registry-reset!) (hash-clear! registry))

(define (panel-manifest-reset!) (set! manifest #f))

(define (panel-manifest-names) (and manifest (sort (map car manifest) string<?)))

(define (panel-manifest-surface name)
  (let ((entry (and manifest (assoc (key name) manifest))))
    (and entry (assoc-ref (cdr entry) "surface"))))

;; Reads DIR/panels.json. An absent file leaves the manifest unset, which is the
;; neutral default: any panel name is accepted. A present but malformed one raises.
(define (panel-manifest-load! dir)
  (let ((file (and dir (string-append dir "/panels.json"))))
    (if (and file (file-exists? file))
        (let ((document (call-with-input-file file json->scm)))
          (unless (and (list? document)
                       (every (lambda (entry)
                                (and (pair? entry) (list? (cdr entry))
                                     (member (assoc-ref (cdr entry) "surface")
                                             '("popout" "window" "overlay"))
                                     (every (lambda (size)
                                              (let ((value (assoc-ref (cdr entry) size)))
                                                (and (exact-integer? value) (positive? value))))
                                            '("max_width" "max_height"))))
                              document))
            (error "Invalid panels.json" file))
          (set! manifest document)
          #t)
        (begin (set! manifest #f) #f))))

(define* (define-panel name #:key module (workers '()))
  (let ((name (key name)))
    (unless (and (list? module) (pair? module) (every symbol? module))
      (error "define-panel needs #:module as a module name list" name module))
    (when (and manifest (not (assoc name manifest)))
      (error "Panel is not in panels.json" name))
    (hash-set! registry name (make-panel-record name module (map key workers)))
    name))

(define (panel-ref name) (hash-ref registry (key name)))

(define (registered-panels) (sort (hash-map->list (lambda (name _) name) registry) string<?))

;; Manifest entries that no define-panel claimed; `hearth check` fails on any.
(define (panel-manifest-unregistered)
  (if manifest
      (filter (lambda (name) (not (hash-ref registry name))) (panel-manifest-names))
      '()))

;; Only a hook the module defines or re-exports counts: a panel that imports
;; another panel must not inherit that panel's hooks.
(define (panel-hook-ref panel hook)
  (let* ((module (or (resolve-module (panel-module panel) #:ensure #f)
                     (error "Panel module not found" (panel-name panel) (panel-module panel))))
         (interface (module-public-interface module))
         (variable (or (module-local-variable module hook)
                       (and interface (module-variable interface hook)))))
    (and variable (variable-bound? variable) (variable-ref variable))))

;; The hook procedure, DEFAULT when the module does not export it, or an error
;; when DEFAULT is the symbol `required`.
(define* (panel-hook panel hook #:optional (default 'required))
  (or (panel-hook-ref panel hook)
      (if (eq? default 'required)
          (error "Panel module lacks a required hook" (panel-name panel) hook)
          default)))
