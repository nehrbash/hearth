(define-module (stage-sidebar)
  #:use-module (hearth view)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-9)
  #:export (sidebar make-person))

(define-record-type <person>
  (make-person id name presence retired? press) person?
  (id person-id) (name person-name) (presence person-presence)
  (retired? person-retired?) (press person-press))

(define strong '((font_weight . 600)))
(define rows-at-once 60)

(define (past? person) (or (person-retired? person) (equal? "offline" (person-presence person))))

(define (presence-tone presence)
  (cond ((equal? presence "working") 'primary)
        ((equal? presence "unknown") 'accent)
        (else 'text-muted)))

(define-component (person-row person)
  (let* ((presence (person-presence person)) (retired? (person-retired? person)))
    (row #:gap 6 #:pad #(3 4 3 4) #:align "center" #:shrink 0 #:radius 6
         #:fill 'surface #:press (person-press person)
      (dot (presence-tone presence))
      (text (person-name person) #:tone (if retired? 'text-muted 'text) #:grow 1 #:basis 0)
      (text (if retired? "retired · " "") presence #:shrink 0
            #:tone (if (equal? presence "working") 'text (presence-tone presence))))))

(define-component (people-section people chat)
  (with-state ((history? #f) (most-rows rows-at-once))
    (let* ((hidden (count past? people))
           (shown (if history? people (remove past? people)))
           (extra (- (length shown) most-rows)))
      (column #:gap 8 #:grow 1 #:basis 0 #:min-height 0
        (row #:align "center" #:height 26 #:shrink 0
          (text "Participants" #:size 14 #:face strong)
          (spacer)
          (and chat (button (car chat) #:fill 'primary-soft #:press (cdr chat))))
        (scroll #:grow 1 #:basis 0 #:min-height 0
          (each (person (if (> extra 0) (take shown most-rows) shown) #:key (person-id person))
            (person-row person))
          (and (> extra 0)
               (button (format #f "Show ~a more" (min extra rows-at-once)) #:fill 'bark
                       #:press (lambda () (set! most-rows (+ most-rows rows-at-once))))))
        (and (or history? (> hidden 0))
             (button (if history? "Hide past participants" (format #f "Past participants (~a)" hidden))
                     #:fill 'bark #:press (lambda () (set! history? (not history?)))))))))

(define-component (waiting-section items effects warning)
  (column #:gap 8 #:grow 1 #:basis 0 #:min-height 0
    (if (null? items)
        (text "Nothing needs you" #:size 14 #:face strong #:tone 'text-muted)
        (text "Waiting for you: " (length items) #:size 14 #:face strong #:tone 'accent))
    (scroll #:gap 6 #:grow 1 #:basis 0 #:min-height 0
      (each (item items #:key (cdr item))
        (button (car item) #:fill 'primary-soft #:press (cdr item) #:height 34)))
    (and effects (button (car effects) #:fill 'bark #:press (cdr effects) #:height 30))
    (and warning (text warning #:size 12 #:tone 'danger))))

;; PEOPLE is #f before the first snapshot. CHAT, EFFECTS and each of WAITING are (LABEL . ACTION).
(define-component (sidebar people #:key chat (waiting '()) effects warning)
  (column #:fill 'surface #:border 'hairline #:radius 12 #:pad #(8 12 12 12) #:gap 10
    (people-section (or people '()) chat)
    (and people (divider))
    (and people (waiting-section waiting effects warning))))
