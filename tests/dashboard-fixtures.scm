(define-module (dashboard-fixtures)
  #:use-module (json)
  #:use-module (srfi srfi-1)
  #:export (wire upower mpris hyprland tasks))

(define (wire value) (json-string->scm (scm->json-string value)))

(define (upower timestamp)
  `((version . 1) (service . "upower") (status . "available") (observed_at_ms . ,timestamp)
    (state . ((on_battery . #t)
              (display . ((presence . "present") (kind . "battery") (raw_kind . 2)
                          (state . "discharging") (raw_state . 2)
                          (charge . ((kind . "percentage") (value . 63.4)))
                          (time_to_empty_seconds . 5022) (time_to_full_seconds . null)))))
    (error . null)))

(define player
  '((name . "org.mpris.MediaPlayer2.fixture") (owner . ":1.42") (identity . "Woodland Player")
    (playback_status . "playing") (position_us . 72000000) (volume . 0.4) (rate . 1.0)
    (shuffle . null) (loop_status . null)
    (metadata . ((track_id . "/org/mpris/MediaPlayer2/track/7") (title . "Moonlit branches")
                 (artist . #("The Canopy")) (album . "Night grove") (length_us . 270000000)
                 (art_url . null) (url . null)))
    (capabilities . ((control . #t) (play . #t) (pause . #t) (next . #t) (previous . #t) (seek . #t)))))

(define (mpris timestamp)
  `((version . 1) (service . "mpris") (status . "available") (observed_at_ms . ,timestamp)
    (state . ((players . ,(vector player)))) (error . null)))

(define workspaces
  (list->vector
   (map (lambda (index)
          `((id . ,index) (name . ,(number->string index)) (monitor . "DP-1") (windows . ,(modulo index 3))))
        (iota 8 1))))

(define (hyprland timestamp)
  `((version . 1) (service . "hyprland") (status . "available") (observed_at_ms . ,timestamp)
    (state . ((instance . "fixture")
              (monitors . #(((name . "DP-1") (focused . #t) (active_workspace . 1) (special_workspace . null))))
              (workspaces . ,workspaces))) (error . null)))

(define (tasks timestamp generated)
  `((version . 1) (service . "tasks") (status . "available") (observed_at_ms . ,timestamp)
    (state . ((generated_at . ,generated) (filter . "@work")
              (pomodoro . ((enabled . #t) (on-break . #f) (clocked-in . #t) (percent . 50.0)
                           (time . "25:00") (remaining-seconds . 1500) (total-seconds . 3000)
                           (task . "Prepare report") (summary . "Prepare report 25:00")
                           (keystrokes . 12) (keystrokes-target . 100)))
              (prefs . ((pomodoro-on-clock-in . #t) (clock-in-reminders . #t)))
              (counts . ((total . 11) (visible . 11)))
              (tasks . ,(list->vector
                         (map (lambda (index)
                                `((title . ,(format #f "Task ~a" index)) (state . "TODO")
                                  (project . "Project") (projectKey . "project-id")
                                  (projectHeading . #f) (tags . #("review"))))
                              (iota 11))))))
    (error . null)))
