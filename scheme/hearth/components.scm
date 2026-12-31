(define-module (hearth components)
  #:pure
  #:use-module (hearth pure)
  #:use-module (hearth view)
  #:replace (rule)
  #:export (pill small-pill button-row pager icon-button spinner
            card labelled title heading caption notice confirmation panel-body placeholder
            switch toggle-row radio radio-row slider progress
            form section note form-row form-text form-toggle form-link form-info form-item form-stepper
            form-select form-slider form-field field-text form-button form-placeholder
            with-value plain-key))

;; Controls and layouts any panel can use, in the language of docs/view.md. They name roles of the
;; theme (`edge', `track', `row') and never how those look.
;;
;; An ACTION is whatever the host understands; #f disables the control. One that picks a value
;; adds it to the end of its action: (slider '(volume 3) 0.4) gives (volume 3 0.52). A procedure
;; gets it as its argument.

(define (with-value action value)
  (if (procedure? action)
      (action value)
      (append (if (list? action) action (list action)) (list value))))

(define (field event name)
  "What an input EVENT holds under NAME, a string."
  (or (assoc-ref event name) (assoc-ref event (string->symbol name))))

(define (plain-key event)
  "The name of the key EVENT is about, or #f."
  (and (equal? "keypress" (field event "event")) (field event "name")))

(define (clamp value low high) (max low (min high value)))

(define (ink tone enabled?)
  (cond ((not enabled?) 'text-muted)
        ((equal? tone 'primary) 'on-primary)
        ((equal? tone 'danger) 'on-danger)
        (else 'text)))

;;; Buttons

(define-component (spinner #:key (size 16) (tone 'primary))
  (part "spinner" #:tone tone #:width size #:height size #:shrink 0))

(define-component (rule) (part "rule" #:self "stretch" #:shrink 0))

;; Shows disabled without an ACTION. BUSY? puts a spinner where the icon is.
(define-component (pill label action #:key (tone 'surface-raised) (size 'normal) glyph busy? tip
                        (pad #(8 16 8 16)))
  (let* ((live? (or action busy?))
         (accent? (member tone '(primary danger)))
         ;; Muted text is unreadable on an accent fill.
         (tone (if (and accent? (not live?)) 'surface-raised tone)))
    (row #:press action #:tip tip #:fill tone #:hover tone #:focus 'accent #:lift (and action 1)
         #:border (and live? (not accent?) 'edge)
         #:radius 999 #:pad pad #:gap 8 #:align "center" #:justify "center" #:shrink 0
      (cond (busy? (spinner #:tone (ink tone #t)))
            (glyph (icon glyph #:size 16 #:focus 'background #:tone (ink tone action)))
            (else #f))
      (text label #:size size #:focus 'background #:tone (ink tone action)))))

;; As tall with an icon as without, for rows of buttons in a narrow panel.
(define-component (small-pill label action #:key (tone 'surface-raised) glyph busy?)
  (pill label action #:tone tone #:glyph glyph #:busy? busy? #:height 32 #:pad #(0 14 0 14)))

(define-component (button-row #:rest buttons)
  (row #:justify "center" #:align "stretch" #:wrap #t #:gap 8 #:pad #(6 0 6 0) #:shrink 0 buttons))

;; A view, or #f when there is one page. PAGE counts from 0.
(define (pager page pages previous next)
  (and (> pages 1)
       (row #:justify "center" #:align "center" #:gap 12 #:pad #(6 0 6 0) #:shrink 0
         (pill "Previous" (and (> page 0) previous))
         (text "Page " (+ 1 page) " of " pages #:tone 'text-muted)
         (pill "Next" (and (< (+ 1 page) pages) next)))))

;; LABEL says what the button does. FILL is what it stands on, if anything.
(define-component (icon-button glyph label action #:key checked? fill (tone 'text) (size 32) (icon-size 18)
                               busy? autofocus)
  (row #:press action #:tip label #:autofocus autofocus
       #:width size #:height size #:radius (/ size 2) #:shrink 0 #:align "center" #:justify "center"
       #:fill (if checked? 'primary fill) #:border (and fill (not checked?) 'edge)
       #:focus (cond (checked? 'accent) (fill 'primary-soft) (else 'press-focus))
    (if busy?
        (spinner #:size icon-size #:tone (if checked? 'on-primary 'primary))
        (icon glyph #:size icon-size
              #:tone (cond (checked? 'on-primary) (action tone) (else 'text-muted))))))

;;; Text and boxes

(define-component (title label) (text label #:size 'large))
(define-component (heading label #:key (tone 'text) (size 'larger)) (text label #:size size #:tone tone))
(define-component (caption label #:key (tone 'text-muted) (overflow "ellipsis"))
  (text label #:size 'smaller #:tone tone #:overflow overflow))

(define-component (labelled name detail)
  (column #:grow 1 #:min-width 0
    (text name #:size 'larger)
    (and detail (text detail #:size 'small #:tone 'text-muted))))

(define-component (card #:key (tone 'surface-raised) (pad #(8 12 8 12)) input #:rest children)
  (row #:align "center" #:gap 12 #:pad pad #:fill tone #:radius 14 #:input input
    children))

;; Something went wrong, said on the danger colour.
(define-component (notice name #:optional detail)
  (column #:gap 4 #:pad #(10 14 10 14) #:fill 'danger #:radius 14
    (text name #:tone 'on-danger #:overflow "wrap")
    (and detail (text detail #:tone 'on-danger #:overflow "wrap"))))

(define-component (placeholder glyph label #:key detail)
  (column #:align "center" #:gap 6 #:pad 20
    (icon glyph #:size 32 #:tone 'text-muted)
    (text label #:size 'larger #:tone 'text-muted #:overflow "wrap")
    (and detail (caption detail #:overflow "wrap"))))

(define-component (panel-body width #:key (gap 8) #:rest children)
  (column #:width width #:pad 'panel #:gap gap children))

(define-component (confirmation question detail confirm cancel #:key (label "Confirm") (tone 'primary)
                                (width 440))
  (overlay #:fill 'scrim #:radius 14
    (column #:width width #:pad 24 #:gap 12 #:fill 'surface-raised #:radius 14
      (text question #:size 'extra-large #:overflow "wrap")
      (and detail (text detail #:size 'larger #:tone 'text-muted #:overflow "wrap"))
      (row #:gap 12
        (pill label confirm #:tone tone #:size 'larger #:grow 1)
        (pill "Cancel" cancel #:tone 'surface #:size 'larger #:grow 1)))))

;;; Choices

(define-component (switch-thumb on? enabled?)
  (row #:at (vector (if on? 23 3) 3) #:glide 150 #:ease 150 #:width 18 #:height 18 #:radius 9
       #:fill (cond (on? (if enabled? 'on-primary (tint 'on-primary 0.45)))
                    (enabled? 'thumb)
                    (else (tint 'text-muted 0.4)))))

(define (track-fill on? enabled?)
  (cond ((not on?) 'track) (enabled? 'primary) (else (tint 'primary 0.45))))

(define-component (switch on? action #:key tip)
  (row #:press action #:tip tip #:width 44 #:height 24 #:radius 12 #:shrink 0 #:ease 150
       #:fill (track-fill on? action) #:border (and (not on?) 'track-edge)
       #:hover (track-fill on? action) #:focus (if on? 'accent 'primary-soft)
    (switch-thumb on? action)))

(define-component (toggle-row label on? action #:key detail)
  (row #:align "center" #:gap 12 #:min-height 28
    (column #:grow 1 #:basis 0 #:min-width 0
      (text label)
      (and detail (caption detail #:overflow "wrap")))
    (switch on? action)))

(define-component (radio checked?)
  (row #:align "center" #:justify "center" #:width 18 #:height 18 #:shrink 0 #:radius 9
       #:border (if checked? 'primary 'text-muted)
    (and checked? (dot 'primary 8))))

(define-component (radio-row label checked? action #:key detail)
  (row #:press action #:focus 'press-focus #:radius 10 #:align "center" #:gap 10 #:pad #(5 8 5 8)
       #:min-height 30 #:grow 1
    (radio checked?)
    (column #:grow 1 #:basis 0 #:min-width 0
      (text label #:tone (if action 'text 'text-muted))
      (and detail (caption detail)))))

;;; Amounts

(define (percent fraction)
  (format #f "~a%" (/ (round (* 1000 (inexact->exact (clamp fraction 0 1)))) 10.0)))

(define-component (progress fraction #:key (tone 'primary) (height 6))
  (row #:fill 'track #:radius (/ height 2) #:height height #:shrink 0
    (row #:fill tone #:radius (/ height 2) #:height height #:width (percent fraction))))

;; The fraction EVENT asks of a slider showing FRACTION, or #f.
(define (slid event fraction step)
  (let ((kind (field event "event")) (within (field event "within")) (by (field event "steps_y")))
    (cond ((and (member kind '("press" "drag" "release")) (vector? within))
           (clamp (vector-ref within 0) 0 1))
          ;; Positive wheel steps point down.
          ((and (equal? kind "scroll") (real? by) (not (zero? by)))
           (clamp (- fraction (* step (if (positive? by) 1 -1))) 0 1))
          (else
           (let ((key (plain-key event)))
             (cond ((member key '("Left" "Down")) (clamp (- fraction step) 0 1))
                   ((member key '("Right" "Up")) (clamp (+ fraction step) 0 1))
                   ((equal? key "Home") 0)
                   ((equal? key "End") 1)
                   (else #f)))))))

;; Adds the fraction it is moved to, 0 to 1, to ACTION.
(define-component (slider action fraction #:key (step 0.05) (tone 'primary) tip)
  (let ((fraction (clamp fraction 0 1)))
    (row #:input (and action
                      (lambda (event)
                        (and=> (slid event fraction step) (lambda (to) (with-value action to)))))
         #:tip tip #:focus 'press-focus #:radius 6 #:height 24 #:align "center" #:min-width 40
      (row #:grow 1 #:height 8 #:fill 'track #:radius 4 #:align "center"
        (row #:width (percent fraction) #:height 8 #:radius 4 #:fill (if action tone 'text-muted))
        (row #:width 4 #:height 20 #:radius 2 #:shrink 0 #:fill (if action tone 'text-muted))))))

;;; Forms: pages of settings

(define-component (form #:key (gap 2) #:rest children) (column #:gap gap children))

(define-component (section label #:key first?)
  (column #:pad (vector (if first? 0 18) 8 4 8) #:shrink 0
    (text label #:size 'smaller #:tone 'primary #:spacing 1.2)))

(define-component (note label #:key (tone 'text-muted))
  (column #:pad #(4 8 4 8) #:shrink 0 (text label #:tone tone #:overflow "wrap")))

(define-component (form-button label action #:key (tone 'surface-raised) glyph busy?)
  (pill label action #:tone tone #:glyph glyph #:busy? busy? #:pad #(10 20 10 20)))

;; A framed line. With PRESS or INPUT the whole of it is the control.
(define-component (form-row #:key press input capture selected? (height 52) autofocus #:rest children)
  (row #:press press #:input input #:capture capture #:autofocus autofocus
       #:fill (if selected? 'row-selected 'row) #:border (if selected? (tint 'primary 0.7) 'row-edge)
       #:hover (and (or press input) 'row-hover) #:focus (and (or press input) 'primary-soft)
       #:align "center" #:gap 12 #:pad #(8 20 8 20) #:min-height height #:shrink 0
    children))

;; Stands where a list has nothing to show.
(define-component (form-placeholder glyph label)
  (form-row (placeholder glyph label #:grow 1)))

(define-component (form-text label detail enabled?)
  (column #:grow 1 #:basis 0 #:min-width 0
    (text label #:tone (if enabled? 'text (tint 'text 0.45)))
    (and detail (not (string-null? detail))
         (text detail #:size 'small #:overflow "wrap"
               #:tone (if enabled? 'text-muted (tint 'text-muted 0.45))))))

(define-component (form-toggle label on? action #:key detail)
  (form-row #:press action
    (form-text label detail action)
    (row #:width 44 #:height 24 #:radius 12 #:shrink 0 #:ease 150
         #:fill (track-fill on? action) #:border (and (not on?) 'track-edge)
      (switch-thumb on? action))))

(define-component (form-link glyph label action #:key detail)
  (form-row #:press action
    (and glyph (icon glyph #:tone 'text-muted))
    (form-text label detail action)
    (icon "chevron_right" #:tone 'text-muted)))

(define-component (form-info label value)
  (form-row
    (text label #:grow 1 #:shrink 0)
    (text value #:tone 'text-muted #:overflow "wrap" #:max-width "60%")))

;; PICTURE is a view shown before the label; CHILDREN come after it.
(define-component (form-item label action #:key detail picture glyph selected? #:rest children)
  (form-row #:press action #:selected? selected?
    (or picture (and glyph (icon glyph #:size 22 #:tone 'text-muted)))
    (form-text label detail #t)
    children))

(define (stepped value by from to)
  (let ((rounded (/ (round (* 1000 (inexact->exact (clamp (+ value by) from to)))) 1000)))
    (if (integer? rounded) rounded (exact->inexact rounded))))
(define (number-text value)
  (number->string (if (integer? value) (inexact->exact value) (exact->inexact value))))

;; Adds the new value to ACTION.
(define-component (form-stepper label value action #:key detail (from 0) (to 99) (step 1) (show number-text))
  (let ((button (lambda (glyph tip by possible?)
                  (icon-button glyph tip
                               (and action possible?
                                    (let ((next (lambda () (with-value action (stepped value by from to)))))
                                      (if (procedure? action) next (next))))
                               #:fill 'surface-raised))))
    (form-row
      (form-text label detail action)
      (button "remove" "Less" (- step) (> value from))
      (row #:min-width 48 #:justify "center" #:shrink 0 (text (show value)))
      (button "add" "More" step (< value to)))))

;; OPTIONS are labels; adds the number of the one picked to ACTION. CURRENT is a number, #f for none
;; of them, or a string to show instead.
(define-component (form-select label options current action #:key detail)
  (with-state ((open? #f))
    (let ((escape (lambda (event)
                    (and (equal? "Escape" (plain-key event)) (begin (set! open? #f) #t)))))
      (column #:gap 2 #:shrink 0
        (form-row #:press (and action (lambda () (set! open? (not open?)) #t))
                  #:input (and open? escape) #:capture '("Escape")
          (form-text label detail action)
          (text (cond ((string? current) current)
                      ((and current (< -1 current (length options))) (list-ref options current))
                      (else "—"))
                #:tone 'primary)
          (icon (if open? "expand_less" "expand_more") #:tone 'text-muted))
        (and open? action
             (map (lambda (option index)
                    (form-row #:press (lambda () (set! open? #f) (with-value action index))
                              #:input escape #:capture '("Escape") #:height 40 #:selected? (equal? index current)
                      (row #:width 22 #:shrink 0
                        (and (equal? index current) (icon "check_circle" #:tone 'primary)))
                      (text option #:grow 1)))
                  options (iota (length options))))))))

(define-component (form-slider glyph label shown fraction action #:key (step 0.05))
  (form-row #:height 72
    (and glyph (icon glyph #:tone 'text-muted))
    (column #:grow 1 #:gap 6
      (row #:gap 8 (text label #:grow 1) (text shown #:tone 'text-muted))
      (slider action fraction #:step step))))

;; TEXT with a caret at CURSOR, or without one when that is #f. MASK is shown for each character.
(define-component (field-text content cursor hint #:key mask (size 'normal))
  (let ((shown (if mask (string-concatenate (map (lambda (_) mask) (string->list content))) content)))
    (cond (cursor
           (let ((at (min (string-length shown) (* cursor (if mask (string-length mask) 1)))))
             (text (substring shown 0 at) "│" (substring shown at) #:size size)))
          ((string-null? content) (text hint #:size size #:tone 'text-muted))
          (else (text shown #:size size)))))

;; The host edits: it gets ACTION with each event that is typed here.
(define-component (form-field label content cursor action #:key (hint label) detail mask)
  (form-row #:input action #:selected? (->bool cursor)
    (column #:grow 1 #:gap 2 #:min-width 0
      (text label #:size 'small #:tone 'primary)
      (field-text content cursor hint #:mask mask)
      (and detail (text detail #:size 'small #:tone 'text-muted #:overflow "wrap")))))
