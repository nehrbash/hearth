(define-module (wallpaper-ui)
  #:use-module (ui)
  #:use-module (controls)
  #:use-module (theme)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-9)
  #:use-module (srfi srfi-13)
  #:export (make-wallpaper-ui wallpaper-ui-update! wallpaper-ui-activate! wallpaper-ui-input!
            wallpaper-ui-nodes wallpaper-ui-data wallpaper-ui-status wallpaper-ui-page
            wallpaper-ui-current wallpaper-page-size))

(define wallpaper-page-size 9)
(define max-entries 48)

(define (field value key) (and (list? value) (ui-field value key)))

(define-record-type <wallpaper-ui>
  (%make-wallpaper-ui entries count current status page pending)
  wallpaper-ui?
  (entries entries set-entries!)
  (count entry-count set-count!)
  (current wallpaper-ui-current set-current!)
  (status wallpaper-ui-status set-status!)
  (page wallpaper-ui-page set-page!)
  (pending pending set-pending!))

(define (make-wallpaper-ui)
  (%make-wallpaper-ui (make-vector max-entries #f) #f #f "Loading wallpapers…" 0 #f))

(define (pages model)
  (max 1 (quotient (+ (or (entry-count model) 0) (- wallpaper-page-size 1)) wallpaper-page-size)))

(define (valid-thumb? thumb)
  (and (list? thumb) (number? (field thumb "width")) (number? (field thumb "height"))
       (string? (field thumb "png"))))

(define (wallpaper-ui-update! model message)
  (let ((type (field message "type")))
    (cond
      ((equal? type "entry")
       (let ((index (field message "index")) (path (field message "path")))
         (and (exact-integer? index) (<= 0 index) (< index max-entries) (string? path)
              (begin
                (vector-set! (entries model) index
                             (list path
                                   (let ((name (field message "name"))) (if (string? name) name path))
                                   (let ((thumb (field message "thumb"))) (and (valid-thumb? thumb) thumb))))
                #t))))
      ((equal? type "listing")
       (let ((count (field message "count")) (current (field message "current"))
             (status (field message "status")))
         (set-count! model (if (exact-integer? count) (min count max-entries) 0))
         (set-current! model (and (string? current) current))
         (set-pending! model #f)
         (set-status! model
                      (cond ((equal? status "ready")
                             (if (field message "truncated")
                                 (format #f "First ~a wallpapers" max-entries)
                                 "Choose a wallpaper"))
                            ((equal? status "applied") "Wallpaper changed")
                            ((string? status) status)
                            (else "")))
         (set-page! model (min (wallpaper-ui-page model) (- (pages model) 1)))
         #t))
      ((equal? type "unavailable")
       (set-pending! model #f)
       (set-status! model "Wallpaper service unavailable")
       #t)
      (else #f))))

(define (indexed key prefix)
  (and (string? key) (string-prefix? prefix key)
       (let ((index (string->number (substring key (string-length prefix)))))
         (and (exact-integer? index) (>= index 0) index))))

(define (wallpaper-ui-activate! model key send)
  (let ((pick (indexed key "wallpaper-pick-")))
    (cond
      ((equal? key "wallpaper-previous")
       (and (> (wallpaper-ui-page model) 0)
            (begin (set-page! model (- (wallpaper-ui-page model) 1)) #t)))
      ((equal? key "wallpaper-next")
       (and (< (wallpaper-ui-page model) (- (pages model) 1))
            (begin (set-page! model (+ (wallpaper-ui-page model) 1)) #t)))
      ((and pick (not (pending model)) (entry-count model) (< pick (entry-count model))
            (vector-ref (entries model) pick))
       (send `((type . "set") (index . ,pick)))
       (set-pending! model #t)
       (set-status! model (format #f "Applying ~a…" (cadr (vector-ref (entries model) pick))))
       #t)
      (else #f))))

(define (wallpaper-ui-input! model message send)
  (let ((event (field message "event")) (name (field message "name")))
    (cond
      ((equal? event "activate") (wallpaper-ui-activate! model (field message "key") send))
      ((and (equal? event "keypress") (member name '("Left" "Page_Up")))
       (wallpaper-ui-activate! model "wallpaper-previous" send))
      ((and (equal? event "keypress") (member name '("Right" "Page_Down")))
       (wallpaper-ui-activate! model "wallpaper-next" send))
      (else #f))))

(define (wallpaper-ui-data model) '((surface . "wallpaper")))

(define (clip text limit)
  (if (> (string-length text) limit) (string-append (substring text 0 (- limit 1)) "…") text))

(define (wallpaper-ui-nodes model)
  (let ((nodes '()) (muted (theme-color 'text-muted)) (text-color (theme-color 'text))
        (first (* (wallpaper-ui-page model) wallpaper-page-size)))
    (define (add node) (set! nodes (cons node nodes)))
    (define (label key x y w h text size color)
      (add `((key . ,key) (kind . "text") (order . 2) (bounds . ,(vector x y w h))
             (text . ,text) (font_size . ,size) (color . ,color))))
    (add `((key . "background") (kind . "rect") (bounds . #(0 0 720 760))
           (color . ,(theme-color 'background))))
    (add `((key . "wallpaper-focus") (kind . "rect") (bounds . #(0 0 1 1))
           (color . ,(theme-color 'background)) (input . #t) (autofocus . #t)))
    (label "wallpaper-title" 24 18 672 38 "Wallpaper" (assq-ref font-size 'extra-large) text-color)
    (label "wallpaper-status" 24 62 672 26 (wallpaper-ui-status model) (assq-ref font-size 'larger) muted)
    (for-each
      (lambda (slot)
        (let* ((index (+ first slot)) (entry (and (entry-count model) (< index (entry-count model))
                                                  (vector-ref (entries model) index))))
          (when entry
            (let* ((x (+ 24 (* (remainder slot 3) 232))) (y (+ 104 (* (quotient slot 3) 196)))
                   (suffix (number->string index))
                   (current? (equal? (car entry) (wallpaper-ui-current model))))
              (add `((key . ,(string-append "wallpaper-card-" suffix)) (kind . "rect")
                     (bounds . ,(vector x y 216 184))
                     (color . ,(theme-color (if current? 'primary-soft 'surface)))))
              (if (caddr entry)
                  (add `((key . ,(string-append "wallpaper-thumb-" suffix)) (kind . "image") (order . 2)
                         (bounds . ,(vector (+ x 12) (+ y 12) 192 108)) (image . ,(caddr entry))))
                  (label (string-append "wallpaper-nothumb-" suffix) (+ x 12) (+ y 52) 192 24
                         "No preview" (assq-ref font-size 'normal) muted))
              (for-each add (scene-button-nodes (string-append "wallpaper-pick-" suffix)
                                                (+ x 12) (+ y 132) 192 40
                                                (clip (cadr entry) 20) (not (pending model))
                                                (if current? 'primary 'surface)
                                                #:text-size (assq-ref font-size 'normal)))))))
      (iota wallpaper-page-size))
    (when (> (pages model) 1)
      (for-each add (scene-button-nodes "wallpaper-previous" 24 704 140 40 "Previous"
                                        (> (wallpaper-ui-page model) 0) 'surface
                                        #:text-size (assq-ref font-size 'larger)))
      (label "wallpaper-page" 180 712 200 24
             (format #f "Page ~a of ~a" (+ 1 (wallpaper-ui-page model)) (pages model))
             (assq-ref font-size 'normal) muted)
      (for-each add (scene-button-nodes "wallpaper-next" 556 704 140 40 "Next"
                                        (< (wallpaper-ui-page model) (- (pages model) 1)) 'surface
                                        #:text-size (assq-ref font-size 'larger))))
    (list->vector (reverse nodes))))
