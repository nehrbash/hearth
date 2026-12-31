(define-module (hearth theme)
  #:use-module (json)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-13)
  #:export (core-color-tokens theme-install! theme-installed? theme-reset! theme-load-json!
            theme-color theme-linear-color theme-spacing theme-font-size
            theme-spacings theme-font-sizes
            theme-revision
            theme-frame-set! theme-frame theme-merge-set! theme-merge
            theme-merge-frame
            theme-roles-set! theme-icons-set! theme-icon theme-parts-set! theme-part
            theme-watch-set! theme-poll!))

(define core-color-tokens
  '(background surface surface-raised primary primary-soft on-primary accent
    text text-muted danger on-danger scrim))

(define (rgb value)
  (vector (/ (logand (ash value -16) #xff) 255.0)
          (/ (logand (ash value -8) #xff) 255.0)
          (/ (logand value #xff) 255.0) 1))

(define default-colors
  `((background . ,(rgb #x14161a))
    (surface . ,(rgb #x1e2126))
    (surface-raised . ,(rgb #x292d34))
    (primary . ,(rgb #x6e9bd1))
    (primary-soft . ,(rgb #x2b3a4f))
    (on-primary . ,(rgb #x0b1522))
    (accent . ,(rgb #xd1a05e))
    (text . ,(rgb #xe6e8eb))
    (text-muted . ,(rgb #xa3a8b0))
    (danger . ,(rgb #xf08a80))
    (on-danger . ,(rgb #x400a05))
    (scrim . #(0 0 0 0.72))))

(define default-spacing
  '((extra-small . 4) (small . 8) (medium . 12) (large . 16)
    (large-increased . 20) (extra-large . 28) (extra-large-increased . 32)
    (extra-extra-large . 48) (panel . 16)))

(define default-font-size
  '((small . 11) (smaller . 12) (normal . 13) (larger . 15)
    (large . 18) (extra-large . 28)))

(define %colors default-colors)
(define spacings default-spacing)
(define font-sizes default-font-size)
(define installed? #f)
(define revision 0)
(define frame-proc #f)
(define merge #f)
(define watch-proc #f)

;; Entries in OVERRIDES replace same-named entries in BASE; new names are appended.
(define (overlay base overrides)
  (append (filter (lambda (entry) (not (assq (car entry) overrides))) base) overrides))

(define (token-name name)
  (cond ((symbol? name) name)
        ((string? name) (string->symbol name))
        (else (error "Theme token name must be a symbol or string" name))))

(define (check-color name value)
  (unless (and (vector? value) (= 4 (vector-length value))
               (every (lambda (channel) (and (real? channel) (<= 0 channel 1)))
                      (vector->list value)))
    (error "Theme colour must be a vector of four channels in 0..1" name value)))

(define (check-number name value)
  (unless (and (real? value) (>= value 0))
    (error "Theme size must be a non-negative number" name value)))

(define (normalize entries check)
  (map (lambda (entry)
         (let ((name (token-name (car entry))))
           (check name (cdr entry))
           (cons name (cdr entry))))
       entries))

;; Tokens given here are laid over the neutral defaults, so the core set is
;; always complete. A repeated install starts again from the defaults.
(define* (theme-install! #:key (colors '()) (spacing '()) (font-size '()))
  (let ((colors (normalize colors check-color))
        (spacing (normalize spacing check-number))
        (font-size (normalize font-size check-number)))
    (set! %colors (overlay default-colors colors))
    (set! spacings (overlay default-spacing spacing))
    (set! font-sizes (overlay default-font-size font-size))
    (set! revision (+ 1 revision))
    (set! installed? #t)))

(define (theme-installed?) installed?)
;; Changes whenever a colour, spacing or font size may have.
(define (theme-revision) revision)

(define (theme-reset!)
  (set! %colors default-colors)
  (set! spacings default-spacing)
  (set! font-sizes default-font-size)
  (set! frame-proc #f)
  (set! merge #f)
  (set! watch-proc #f)
  (set! roles '())
  (set! icons-proc #f)
  (set! parts '())
  (set! revision (+ 1 revision))
  (set! installed? #f))

(define (parse-hex name text)
  (let* ((digits (if (string-prefix? "#" text) (substring text 1) text))
         (count (string-length digits)))
    (unless (and (memv count '(6 8)) (string-every char-set:hex-digit digits))
      (error "Theme colour must be #rrggbb or #rrggbbaa" name text))
    (let ((byte (lambda (index)
                  (/ (string->number (substring digits (* 2 index) (+ 2 (* 2 index))) 16) 255.0))))
      (vector (byte 0) (byte 1) (byte 2) (if (= count 8) (byte 3) 1)))))

(define (section document key)
  (let ((value (assoc-ref document key)))
    (cond ((not value) '())
          ((list? value) value)
          (else (error "Theme section must be an object" key)))))

(define* (theme-load-json! file #:key (colors '()))
  "Install the theme in FILE, with COLORS (sRGB vectors by token name) laid over
its own."
  (let ((document (call-with-input-file file json->scm)))
    (unless (list? document) (error "Theme file must hold a JSON object" file))
    (let ((entries (section document "colors")))
      (for-each (lambda (entry)
                  (unless (string? (cdr entry))
                    (error "Theme colour must be a string" (car entry))))
                entries)
      (theme-install!
        #:colors (overlay
                  (map (lambda (entry)
                         (cons (token-name (car entry)) (parse-hex (car entry) (cdr entry))))
                       entries)
                  (normalize colors check-color))
        #:spacing (section document "spacing")
        #:font-size (section document "font_size")))))

(define (theme-linear-color color)
  (vector (expt (vector-ref color 0) 2.2)
          (expt (vector-ref color 1) 2.2)
          (expt (vector-ref color 2) 2.2)
          (vector-ref color 3)))

(define (lookup table name kind)
  (let ((entry (assq name table)))
    (unless entry (error (string-append "Unknown theme " kind " token") name))
    (cdr entry)))

(define (theme-color name)
  "The linear colour of the token or role NAME."
  (cond ((assq name %colors) => (lambda (entry) (theme-linear-color (cdr entry))))
        ((or (assq name roles) (assq name default-roles)) => (lambda (entry) ((cdr entry))))
        (else (error "Unknown theme colour token" name))))

;;; Roles, icons and parts: what a theme may draw its own way, by name

(define (faint name opacity)
  (lambda ()
    (let ((color (theme-color name)))
      (vector (vector-ref color 0) (vector-ref color 1) (vector-ref color 2) opacity))))

;; Colours that follow from others unless the theme says otherwise, each a procedure returning
;; a linear one.
(define default-roles
  `((edge . ,(faint 'text 0.12))              ; round a button or field
    (tip-edge . ,(faint 'text 0.2))
    (rule . ,(faint 'text 0.12))
    (press-focus . ,(faint 'primary 0.2))     ; under what has the keyboard and no fill of its own
    (track . ,(lambda () (theme-color 'surface-raised))) ; of a slider, or a switch that is off
    (track-edge . ,(faint 'text 0.2))
    (thumb . ,(lambda () (theme-color 'text-muted)))
    (row . ,(lambda () (theme-color 'surface)))          ; a line of a form
    (row-edge . ,(faint 'text 0.08))
    (row-hover . ,(lambda () (theme-color 'surface-raised)))
    (row-selected . ,(lambda () (theme-color 'primary-soft)))))
(define roles '())
(define (theme-roles-set! entries)
  "Lay ENTRIES, (NAME . PROCEDURE), over the roles there are; each returns a linear colour."
  (set! roles (overlay roles entries))
  (set! revision (+ 1 revision)))

;; PROC takes an icon's name and whether it is filled, and returns (TEXT . FONT-FAMILY) or #f.
(define icons-proc #f)
(define (theme-icons-set! proc) (set! icons-proc proc) (set! revision (+ 1 revision)))
(define (theme-icon name filled?) (and icons-proc (icons-proc name filled?)))

(define (default-spinner color still?)
  `(((kind . "rect") (radius . 999) (color . #(0 0 0 0)) (border . ((width . 2) (color . ,color)))
     (layout . ((position . "absolute") (left . 0) (top . 0) (right . 0) (bottom . 0))))))
(define (default-rule color still?)
  `(((kind . "rect") (color . ,(theme-color 'rule)) (layout . ((height . 1) (grow . 1))))))
(define default-parts `(("spinner" . ,default-spinner) ("rule" . ,default-rule)))
(define parts '())
(define (theme-parts-set! entries)
  "Lay ENTRIES, (NAME . PROCEDURE), over the parts there are. Each takes a linear colour and
whether it must stand still, and returns nodes for a centred row in the place it is given."
  (set! parts (append entries parts))
  (set! revision (+ 1 revision)))
(define (theme-part name)
  (or (assoc-ref parts name) (assoc-ref default-parts name) (error "Unknown theme part" name)))
(define (theme-spacing name) (lookup spacings name "spacing"))
(define (theme-font-size name) (lookup font-sizes name "font-size"))
(define (theme-spacings) spacings)
(define (theme-font-sizes) font-sizes)

(define (theme-frame-set! proc)
  (unless (or (not proc) (procedure? proc)) (error "Frame hook must be a procedure or #f" proc))
  (set! frame-proc proc))

(define (default-frame key width height)
  (list `((key . ,(string-append key "-surface")) (kind . "rect") (order . -100)
          (layout . ((position . "absolute") (left . 0) (top . 0) (right . 0) (bottom . 0)))
          (color . ,(theme-color 'surface)))))

(define (theme-frame key width height)
  ((or frame-proc default-frame) key width height))

;; The host stage's blob node that draws the background of panels attached to a
;; screen edge, and their corner radius. The frame hook is not called for them;
;; ORNAMENTS, taking the same arguments, supplies nodes over that background.
(define* (theme-merge-set! blob radius #:optional ornaments)
  (unless (and (string? blob) (real? radius) (>= radius 0))
    (error "Merge needs a blob key and a radius" blob radius))
  (unless (or (not ornaments) (procedure? ornaments))
    (error "Merged ornaments must be a procedure or #f" ornaments))
  (set! merge-ornaments ornaments)
  (set! merge (cons blob radius)))

(define merge-ornaments #f)
(define (theme-merge) merge)

(define (theme-merge-frame key width height)
  (if merge-ornaments (merge-ornaments key width height) '()))

;; PROC takes the monotonic time in ms and returns #t after installing new
;; colours.
(define (theme-watch-set! proc)
  (unless (or (not proc) (procedure? proc)) (error "Watch hook must be a procedure or #f" proc))
  (set! watch-proc proc))

(define (theme-poll! now-ms)
  (and watch-proc (watch-proc now-ms)))
